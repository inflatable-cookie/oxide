//! Leasing a slot: the wait ticket, the attempt, the wait accounting and the
//! record and origin bookkeeping around them.
//!
//! One attempt checks the queue, prepares storage, and then verifies and
//! publishes the claim while the selected ledger generation is locked.
//! [`Store::acquire`] polls, accounts the wait and ends the ticket.

use super::{
    control_io, fenced_state, lock_admission, snapshot, Gate, Holder, Path, Phase, Record, State,
    Store, Ticket, MAX_RECORDS, MAX_TICKETS, WRITER_GENERATION,
};
use crate::cli::Profile;
use crate::freshness::{Built, Prior};
use crate::identity::{self, SlotKey};
use crate::process;
use crate::session_broker::{
    BorrowWait, JoinedSession, PermitController, PermitDenial, PermitGrant,
};
use barge::run::{HostCapacity, HostReservation};
use oxide_storage::lease::admission_cost::front;
use oxide_storage::lease::managed::{with_current_lease_prioritizing, PreparedGrant};
use oxide_storage::lease::{
    LeaseError, LeaseRequest, Leased, LedgerSlot, LedgerView, Profile as LeaseProfile,
    ReuseMeasurement, SlotLayout, SlotOccupancy,
};
use oxide_storage::timing;
use serde::{Deserialize, Serialize};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use super::control_io::{
    bounded_read, ensure_private_dir, file_still_current, lease_error, observe_lock,
    open_admission_file, probe_lock, read_stamped_control, try_admission, FileStamp, Probe,
};
use super::permit_watch::PermitWatch;
use super::status::{Observation, ObservationSource};

#[cfg(test)]
#[path = "admission_retry_tests.rs"]
mod retry_tests;

/// Slots one project identity may keep; a new checkout or a command with no
/// idle compatible slot replaces the least-recently-used eligible idle whole
/// slot of that project (oxide#118, raised to twelve by oxide#177).
pub(crate) const PROJECT_SLOT_CAP: usize = 12;

pub(super) fn checkout_is_orphaned(checkout: Option<&std::path::Path>) -> bool {
    checkout.is_some_and(|path| {
        fs::symlink_metadata(path).is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
    })
}

/// Largest origin document read; the origin is a small JSON record.
pub(super) const MAX_ORIGIN_BYTES: u64 = 8 * 1024 * 1024;

pub(super) const ORIGIN_VERSION: u32 = 1;

pub(super) const WAIT_POLL: Duration = Duration::from_millis(200);

/// The compile origin a record's slot was left with. `mark` is the record's
/// use counter when the origin was written; leasing re-stamps it and Cargo's
/// start advances the counter, so a mismatch means Cargo may have run
/// unrecorded. `origin: None` is an
/// untrusted slot. An untrusted slot is never reused: the next command evicts
/// it and builds cold.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct OriginFile<T = Built> {
    version: u32,
    mark: u64,
    origin: Option<T>,
}

/// The exclusive admission reason returned by one attempt.
#[derive(Debug)]
pub(super) enum Wait {
    Queue(usize),
    Churn,
    HostLimit(usize),
    Checkout,
    ArtifactWriter {
        record: u64,
        slot: String,
    },
    Clean,
    /// Test-only: a project cap is a replacement or a refusal, never a wait
    /// that production admission reports (see [`ProjectCap`]).
    #[cfg(test)]
    ProjectCap,
    Uncertain,
    BargeHeld(String),
    Capacity(Option<String>),
}

impl Wait {
    /// The timing phase a sleep behind this wait belongs to: the same split
    /// the `waited` line reports.
    fn timing_phase(&self) -> timing::Phase {
        match self.category() {
            WaitCategory::Queue => timing::Phase::Queue,
            WaitCategory::HostLimit => timing::Phase::HostLimit,
            WaitCategory::Checkout
            | WaitCategory::Clean
            | WaitCategory::ProjectCap
            | WaitCategory::Uncertain
            | WaitCategory::BargeHeld
            | WaitCategory::Capacity => timing::Phase::OtherWait,
        }
    }

    pub(super) fn category(&self) -> WaitCategory {
        match self {
            Self::Queue(_) | Self::Churn => WaitCategory::Queue,
            Self::HostLimit(_) => WaitCategory::HostLimit,
            Self::Checkout | Self::ArtifactWriter { .. } => WaitCategory::Checkout,
            Self::Clean => WaitCategory::Clean,
            #[cfg(test)]
            Self::ProjectCap => WaitCategory::ProjectCap,
            Self::Uncertain => WaitCategory::Uncertain,
            Self::BargeHeld(_) => WaitCategory::BargeHeld,
            Self::Capacity(_) => WaitCategory::Capacity,
        }
    }

    pub(super) fn describe(&self, max_active: usize) -> String {
        match self {
            Self::Queue(position) => {
                format!("earlier unblocked oxide commands (position {position})")
            }
            Self::Churn => "the pool to settle".to_owned(),
            Self::HostLimit(active) => {
                format!("a build slot ({active} of {max_active} host-wide in use)")
            }
            Self::Checkout => "another oxide command in this checkout".to_owned(),
            Self::ArtifactWriter { slot, .. } => {
                format!("slot {slot} to finish publishing this checkout's artifacts")
            }
            Self::Clean => "oxide clean in this checkout".to_owned(),
            #[cfg(test)]
            Self::ProjectCap => {
                format!("an idle slot of this project (cap {PROJECT_SLOT_CAP} slots)")
            }
            Self::Uncertain => {
                "a slot held by an interrupted command whose Cargo may still run".to_owned()
            }
            Self::BargeHeld(slot_id) => {
                format!("slot {slot_id}'s Barge hold (still held by another process)")
            }
            Self::Capacity(None) => "pool capacity held by running builds".to_owned(),
            Self::Capacity(Some(diagnosis)) => format!("pool capacity ({diagnosis})"),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum WaitCategory {
    Queue,
    HostLimit,
    Checkout,
    Clean,
    ProjectCap,
    Uncertain,
    BargeHeld,
    Capacity,
}

impl WaitCategory {
    pub(super) const ALL: [Self; 8] = [
        Self::Queue,
        Self::HostLimit,
        Self::Checkout,
        Self::Clean,
        Self::ProjectCap,
        Self::Uncertain,
        Self::BargeHeld,
        Self::Capacity,
    ];

    pub(super) fn index(self) -> usize {
        match self {
            Self::Queue => 0,
            Self::HostLimit => 1,
            Self::Checkout => 2,
            Self::Clean => 3,
            Self::ProjectCap => 4,
            Self::Uncertain => 5,
            Self::BargeHeld => 6,
            Self::Capacity => 7,
        }
    }

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Queue => "queue",
            Self::HostLimit => "host limit",
            Self::Checkout => "checkout",
            Self::Clean => "clean",
            Self::ProjectCap => "project cap",
            Self::Uncertain => "uncertain slot",
            Self::BargeHeld => "barge hold",
            Self::Capacity => "capacity",
        }
    }
}

/// Measured monotonic waiting observed by one Oxide command.
#[derive(Debug)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "Admission records each kind of wait independently"
)]
pub(crate) struct WaitAccounting {
    totals: [Duration; WaitCategory::ALL.len()],
    total: Duration,
    active: Option<(WaitCategory, Instant)>,
    observed: bool,
    observed_categories: [bool; WaitCategory::ALL.len()],
    duration_available: bool,
    last_announced: Option<WaitCategory>,
    pub(super) reason_lines: usize,
    pub(super) suppression_announced: bool,
    pub(super) ceiling_announced: bool,
}

impl Default for WaitAccounting {
    fn default() -> Self {
        Self {
            totals: [Duration::ZERO; WaitCategory::ALL.len()],
            total: Duration::ZERO,
            active: None,
            observed: false,
            observed_categories: [false; WaitCategory::ALL.len()],
            duration_available: true,
            last_announced: None,
            reason_lines: 0,
            suppression_announced: false,
            ceiling_announced: false,
        }
    }
}

impl WaitAccounting {
    pub(super) fn observe(&mut self, wait: &Wait, max_active: usize, now: Instant) {
        let reason = wait.describe(max_active);
        self.observe_with_reason(wait, now, &reason);
    }

    pub(super) fn observe_with_reason(&mut self, wait: &Wait, now: Instant, reason: &str) {
        let category = wait.category();
        self.observed = true;
        self.account_active_until(now);
        self.observed_categories[category.index()] = true;
        self.active = Some((category, now));

        // The first ceiling diagnosis matters even after a generic capacity
        // wait or after the ordinary wait notices reached their limit.
        if matches!(wait, Wait::Capacity(Some(_))) && !self.ceiling_announced {
            self.ceiling_announced = true;
            self.last_announced = Some(category);
            eprintln!("oxide: waiting for {reason}; Ctrl-C cancels");
            return;
        }
        if self.last_announced == Some(category) || self.suppression_announced {
            return;
        }
        if self.reason_lines < 8 {
            eprintln!("oxide: waiting for {reason}; Ctrl-C cancels");
            self.reason_lines += 1;
            self.last_announced = Some(category);
        } else {
            eprintln!("oxide: waiting reasons changed; (further changes not shown)");
            self.suppression_announced = true;
        }
    }

    /// End a measured interval at a grant, refusal, cancellation or error.
    pub(crate) fn stop(&mut self, now: Instant) {
        self.account_active_until(now);
    }

    pub(super) fn account_active_until(&mut self, now: Instant) {
        let Some((category, started)) = self.active.take() else {
            return;
        };
        let Some(elapsed) = now.checked_duration_since(started) else {
            self.duration_available = false;
            return;
        };
        if !self.duration_available {
            return;
        }
        let Some(category_total) = self.totals[category.index()].checked_add(elapsed) else {
            self.duration_available = false;
            return;
        };
        let Some(total) = self.total.checked_add(elapsed) else {
            self.duration_available = false;
            return;
        };
        self.totals[category.index()] = category_total;
        self.total = total;
    }

    pub(super) fn completion_line(&self, ending: &str) -> Option<String> {
        if !self.observed {
            return None;
        }
        if !self.duration_available {
            return Some(format!("oxide: wait duration unavailable; {ending}"));
        }
        let Some(total) = format_duration(self.total) else {
            return Some(format!("oxide: wait duration unavailable; {ending}"));
        };
        let Some(categories) = WaitCategory::ALL
            .into_iter()
            .filter(|category| self.observed_categories[category.index()])
            .map(|category| {
                format_duration(self.totals[category.index()])
                    .map(|duration| format!("{} {duration}", category.label()))
            })
            .collect::<Option<Vec<_>>>()
        else {
            return Some(format!("oxide: wait duration unavailable; {ending}"));
        };
        let categories = categories.join(", ");
        Some(format!("oxide: waited {total} ({categories}); {ending}"))
    }

    pub(crate) fn print_completion(&self, ending: &str) {
        if let Some(line) = self.completion_line(ending) {
            eprintln!("{line}");
        }
    }

    /// Time behind other tickets or the active-build limit, excluding time
    /// spent retrying admission and taking the pool locks.
    pub(crate) fn admission_queue_wait(&self) -> Option<Duration> {
        self.duration_available.then_some(())?;
        self.totals[WaitCategory::Queue.index()]
            .checked_add(self.totals[WaitCategory::HostLimit.index()])
    }

    pub(crate) fn summary_text(&self) -> Option<String> {
        if !self.observed {
            return None;
        }
        if !self.duration_available {
            return Some("wait duration unavailable".to_owned());
        }
        Some(format_duration(self.total).map_or_else(
            || "wait duration unavailable".to_owned(),
            |duration| format!("waited {duration}"),
        ))
    }

    pub(crate) fn summary_suffix(&self) -> Option<String> {
        self.summary_text().map(|text| format!(", {text}"))
    }
}

pub(super) fn format_duration(duration: Duration) -> Option<String> {
    let tenths = duration.as_nanos().checked_add(50_000_000)? / 100_000_000;
    Some(format!("{}.{:01}s", tenths / 10, tenths % 10))
}

/// One held slot for the life of a command. The record lock is the liveness
/// proof other commands check before recovering.
#[allow(
    clippy::struct_field_names,
    reason = "lease_id distinguishes the lease token from the record and slot IDs"
)]
pub struct Lease {
    pub slot_id: String,
    pub reused: bool,
    pub build_dir: PathBuf,
    /// The pool's recorded store identity and this slot's incarnation: the
    /// durable binding of anything the command owns inside the slot.
    pub store_id: String,
    pub incarnation: String,
    /// The command's owned child temporary directory (oxide#136), removed at
    /// release after positive writer closure.
    pub scratch: Option<crate::child_temp::Owned>,
    /// The slot's history for the freshness gate.
    pub prior: Prior,
    /// A modelled graph whose Cargo group completed successfully.
    pub completed_graph: Option<crate::graph::Graph>,
    /// Checkout whose idle slot this command took; restored if the gate
    /// refuses.
    pub shared_from: Option<PathBuf>,
    /// The workspace the pool ledger recorded for this slot before the lease
    /// took it; restored with the checkout if the gate refuses it.
    pub previous_workspace: Option<PathBuf>,
    /// The library's reuse walk of this slot generation when it was leased;
    /// `None` for a new slot or a held replay.
    pub measured: Option<ReuseMeasurement>,
    pub(super) lease_id: String,
    pub(super) record: u64,
    /// A reused slot can be refused before Cargo starts. Its ticket stays
    /// parked while the slot counts as an active build.
    pub(crate) retry_ticket: Option<RetryTicket>,
    // Remove the marker before giving up the record lock.
    artifact_writer: Option<super::artifact_writer::Marker>,
    _lock: File,
    // Keep the inherited permit marker locked while this process owns the
    // slot. A crash closes it, making any unsettled record count again.
    _inherited_permit: Option<File>,
    yielded_permit: Option<File>,
    /// The cooperative hold on the slot's Barge root, kept for as long as the
    /// command uses it. A child that kept the inherited descriptor keeps the
    /// root held after this lease is dropped.
    pub(super) root_hold: Option<barge::Hold>,
}

impl Lease {
    /// This command's own slot record, for the checkout barrier that excludes
    /// every other command in the same checkout.
    pub fn record_id(&self) -> u64 {
        self.record
    }

    /// The library's lease identity, recorded in its ledger for this grant.
    pub fn lease_id(&self) -> &str {
        &self.lease_id
    }

    pub(crate) fn finish_artifact_publication(&mut self) {
        self.artifact_writer = None;
    }

    /// Whether this lease currently carries its exclusive Barge root hold.
    pub(crate) fn has_exclusive_hold(&self) -> bool {
        self.root_hold.is_some()
    }

    /// End a settled lease, releasing its root hold last, as a plain drop does.
    /// With the size this release measured, Barge records it instead of walking
    /// the root. Without one, the drop lets Barge measure for itself.
    pub(super) fn close(mut self, size: Option<barge::ReleaseSize>) {
        let root_hold = self.root_hold.take();
        drop(self);
        if let (Some(hold), Some(size)) = (root_hold, size) {
            hold.release(size);
        }
    }

    #[cfg(test)]
    pub(crate) fn drop_hold_for_tests(&mut self) {
        self.root_hold.take();
    }
}

#[allow(
    clippy::large_enum_variant,
    reason = "The acquired slot carries its lease inline through admission"
)]
pub enum Acquired {
    Lease(Lease),
    Interrupted(i32),
    /// The admission window closed while this command was waiting (oxide#140).
    AdmissionExpired,
}

/// What one attempt selected from the pool before the library is asked for
/// the lease. Everything here is a preference: the library rechecks the
/// record's identity, ownership, occupancy and accounting under the pool
/// lock.
pub(super) struct SlotChoice {
    /// The record this command continues on, when the state already holds one.
    existing: Option<usize>,
    /// A record of this checkout exists but is busy.
    busy: bool,
    /// A ledger-idle slot of this checkout was skipped because its Barge hold
    /// is still held by another process.
    barge_held: Option<String>,
    /// The checkout an adopted shared slot came from, restored on refusal.
    shared_from: Option<PathBuf>,
    /// Stale sidecars may be removed once the new control state is durable.
    forgotten: Vec<u64>,
    /// The idle project-cap victim the library may replace.
    replace: Option<(u64, String)>,
    /// The reason this attempt must wait instead of leasing.
    wait: Option<Wait>,
}

pub(super) struct OwnSlotProbe {
    existing: Option<usize>,
    busy: bool,
    barge_held_slot: Option<String>,
}

/// Lazy cache of Barge-held slot IDs for one `choose_slot` pass, fetched at
/// most once and only when an idle owned slot's Barge hold must be checked.
pub(super) struct BargeHolds<'a> {
    pool: &'a Path,
    held: Option<BTreeSet<String>>,
}

impl<'a> BargeHolds<'a> {
    fn new(pool: &'a Path) -> Self {
        Self { pool, held: None }
    }

    fn is_held(&mut self, slot_id: &str) -> Result<bool, String> {
        if self.held.is_none() {
            let held = oxide_storage::lease::managed::barge_held_slots(self.pool)
                .map_err(|error| lease_error("cannot inspect pool slot holds", &error))?;
            self.held = Some(held);
        }
        Ok(self.held.as_ref().is_some_and(|set| set.contains(slot_id)))
    }
}

/// What the project cap allows a record that owns no slot of this project.
pub(super) enum ProjectCap {
    /// The project holds fewer slots than its cap: no replacement is needed.
    Room,
    /// The library may replace this idle whole slot (record ID, slot ID).
    Replace(u64, String),
    /// Nothing may be replaced safely now: wait for this reason.
    Wait(Wait),
}

/// The record an attempt claimed, its lock, the trusted origin read before the
/// use counter advanced and the lease holder string both the record and the
/// library request carry.
pub(super) struct ClaimedRecord {
    record: u64,
    lock: File,
    recorded: Option<Built>,
}

#[cfg(test)]
thread_local! {
    pub(super) static CHURN_TEST: Cell<usize> = const { Cell::new(0) };
    static CHURN_BOUND_TEST: Cell<bool> = const { Cell::new(false) };
    pub(super) static HOST_CHURN_TEST: Cell<usize> = const { Cell::new(0) };
    pub(super) static REGISTRATION_CHURN_TEST: Cell<usize> = const { Cell::new(0) };
    pub(super) static SIMULATE_BOUND_TEST: Cell<bool> = const { Cell::new(true) };
    pub(super) static BEFORE_SLOT_RECHECK: RefCell<Option<Box<dyn FnOnce()>>> = RefCell::new(None);
    pub(super) static BEFORE_PERMIT_RECHECK: RefCell<Option<Box<dyn FnOnce()>>> = RefCell::new(None);
}

struct SlotAttempt<'a> {
    /// `None` for the direct uncontended fast-path (no ticket registered in
    /// `state.tickets`); `Some(id)` for a registered wait ticket or reserved
    /// placement permit.
    ticket: Option<u64>,
    retain_place: bool,
    key: &'a SlotKey,
    profile: Profile,
    permit: Permit,
    label: Option<&'a str>,
    share: bool,
    excluded_shared: &'a BTreeSet<u64>,
    artifact_wait: Option<ArtifactWait>,
    lease_retries: usize,
}

#[derive(Clone, Copy)]
struct ArtifactWait {
    deadline: Instant,
    record: u64,
}

impl ArtifactWait {
    fn deadline(now: Instant) -> Instant {
        // Keep half of the remaining admission window for normal fallback.
        // The optional preference must not consume the hard child-start budget.
        now + crate::budget::admission_deadline()
            .map_or(crate::budget::UNBUDGETED_LOCK_BOUND, |deadline| {
                deadline.saturating_duration_since(now) / 2
            })
    }
}

impl SlotAttempt<'_> {
    fn independent_limit(&self) -> Option<usize> {
        match self.permit {
            Permit::Independent(limit) => Some(limit),
            Permit::Inherited | Permit::Reserved => None,
        }
    }

    fn artifact_wait_expired(&self) -> bool {
        self.artifact_wait
            .is_some_and(|wait| Instant::now() >= wait.deadline)
    }
}

struct SlotPlan<'a> {
    original: &'a State,
    readiness: SlotReadiness,
    permit_watch: PermitWatch,
    claim: Option<PreparedClaim>,
    released_placement: Option<control_io::StagedWrite>,
    selection: Result<SlotChoice, String>,
    reserve: Option<u64>,
}

struct PreparedClaim {
    id: u64,
    new: bool,
    origin: Option<PreparedOrigin>,
    direct_waiter: Option<u64>,
    staged: control_io::StagedWrite,
}

struct PreparedOrigin {
    built: Built,
    stamp: FileStamp,
    staged: Option<control_io::StagedWrite>,
}

pub(super) struct SiblingSnapshot {
    control: PathBuf,
    pub(super) state: State,
    stamp: Option<FileStamp>,
}

impl SiblingSnapshot {
    pub(super) fn still_current(&self) -> Result<bool, String> {
        control_io::control_still_current(&self.control, self.stamp.as_ref())
    }

    fn active(&self) -> Result<usize, String> {
        host_permit_count(&self.control, &self.state.records)
    }
}

struct SlotReadiness {
    stamp: Option<FileStamp>,
    sibling: Option<SiblingSnapshot>,
    cleaning: bool,
    active: usize,
}

impl SlotReadiness {
    fn still_current(&self, state_path: &Path) -> Result<bool, String> {
        if !file_still_current(self.stamp.as_ref(), state_path)? {
            return Ok(false);
        }
        self.sibling
            .as_ref()
            .map_or(Ok(true), SiblingSnapshot::still_current)
    }

    fn capacity_wait(&self, limit: Option<usize>) -> Option<Wait> {
        limit
            .filter(|&limit| self.active >= limit)
            .map(|_| Wait::HostLimit(self.active))
    }
}

struct PermitQueue {
    state: State,
    stamp: Option<FileStamp>,
    sibling: Option<SiblingSnapshot>,
    dead: Vec<u64>,
    active: usize,
    watch: PermitWatch,
}

impl PermitQueue {
    fn still_current(&self, control: &Path) -> Result<bool, String> {
        if !control_io::control_still_current(control, self.stamp.as_ref())? {
            return Ok(false);
        }
        self.sibling
            .as_ref()
            .map_or(Ok(true), SiblingSnapshot::still_current)
    }

    fn sibling_state(&self) -> Option<&State> {
        self.sibling.as_ref().map(|sibling| &sibling.state)
    }
}

#[allow(
    clippy::large_enum_variant,
    reason = "The ready state moves directly into the admission attempt"
)]
enum Readiness {
    Retry,
    Wait(Wait),
    Ready(State, SlotReadiness),
}

struct GrantedAttempt {
    claimed: ClaimedRecord,
    direct_retry: Option<RetryTicket>,
    inherited_permit: Option<File>,
    choice: SlotChoice,
    outcome: Result<Option<Leased>, LeaseError>,
    eviction_note: Option<String>,
    _victim: Option<File>,
}

#[allow(
    clippy::large_enum_variant,
    reason = "A successful attempt moves its grant directly into publication"
)]
enum DecidedAttempt {
    /// With the rename that gave up a placement permit, to sync once the pool
    /// lock is free too.
    Wait(Wait, Option<control_io::Published>),
    Granted(GrantedAttempt),
}

pub(super) fn permit_path(control: &std::path::Path, record: u64) -> PathBuf {
    control
        .join("locks")
        .join(format!("{record}.inherited-permit"))
}

pub(super) fn exec_permit_path(control: &Path, record: u64, marker: &str) -> PathBuf {
    control
        .join("locks")
        .join(format!("{record}.exec-{marker}"))
}

#[derive(Clone, Copy)]
pub(crate) enum ExecPermit {
    Yielded,
    Borrowed,
}

pub(super) fn exec_permit(control: &Path, record: u64) -> Result<Option<ExecPermit>, String> {
    exec_permit_with(control, record, marker_held)
}

fn marker_held(path: &Path) -> Result<bool, String> {
    Ok(matches!(observe_lock(path)?, Probe::Held))
}

fn exec_permit_with(
    control: &Path,
    record: u64,
    yielded: impl FnOnce(&Path) -> Result<bool, String>,
) -> Result<Option<ExecPermit>, String> {
    if !yielded(&exec_permit_path(control, record, "yielded"))? {
        return Ok(None);
    }
    let borrowed = marker_held(&exec_permit_path(control, record, "borrowed"))?;
    Ok(Some(if borrowed {
        ExecPermit::Borrowed
    } else {
        ExecPermit::Yielded
    }))
}

pub(super) fn host_permit_count(control: &Path, records: &[Record]) -> Result<usize, String> {
    count_host_permits(control, records, marker_held)
}

fn count_host_permits(
    control: &Path,
    records: &[Record],
    mut exemption_held: impl FnMut(&Path) -> Result<bool, String>,
) -> Result<usize, String> {
    front::count(|sample| sample.control_records += records.len());
    let mut count = 0;
    for record in records.iter().filter(|record| record.active()) {
        // A placement reservation cannot have started a child. A free
        // record lock ends its ownership even if removal had to be deferred.
        if is_placement_permit(record)
            && matches!(
                observe_lock(&control.join("locks").join(format!("{}.lock", record.id)))?,
                Probe::Free(_)
            )
        {
            continue;
        }
        match exec_permit_with(control, record.id, &mut exemption_held)? {
            Some(ExecPermit::Borrowed) => count += 1,
            None if !exemption_held(&permit_path(control, record.id))? => count += 1,
            Some(ExecPermit::Yielded) | None => {}
        }
    }
    Ok(count)
}

fn permit_snapshot_still_current(watch: &PermitWatch) -> Result<bool, String> {
    #[cfg(test)]
    BEFORE_PERMIT_RECHECK.with(|hook| {
        if let Some(hook) = hook.take() {
            hook();
        }
    });
    watch.still_current()
}

const PLACEMENT_PERMIT: &str = "platform placement";

fn placement_record(id: u64) -> Record {
    Record {
        id,
        identity: PLACEMENT_PERMIT.to_owned(),
        compatibility: PLACEMENT_PERMIT.to_owned(),
        profile: Profile::Quick.label().to_owned(),
        checkout: None,
        phase: Phase::Acquiring,
        process_group: None,
        last_used: 0,
        holder: Some(Holder {
            pid: std::process::id(),
            started_ms: process::started_ms(),
            lease_holder: format!("oxide-{}-{id}", std::process::id()),
            command: Some(PLACEMENT_PERMIT.to_owned()),
        }),
        lease_id: None,
        pending_recovery: None,
        retired: None,
        lost: None,
        last_used_ms: None,
    }
}

fn is_placement_permit(record: &Record) -> bool {
    record.identity == PLACEMENT_PERMIT && record.phase == Phase::Acquiring
}

/// One ticket from the ordinary host queue. On grant, a slotless acquiring
/// record with the same ID counts against the ordinary host limit, including
/// for older binaries and the other pool.
struct PlacementTicket {
    store: Store,
    id: u64,
    sibling_waiter_through: Option<u64>,
    waiter: Option<File>,
    reservation: Option<File>,
}

impl Drop for PlacementTicket {
    fn drop(&mut self) {
        let reserved = self.reservation.take().is_some();
        self.waiter.take();
        // The descriptors release first. Contention here leaves a dead
        // ticket and a pre-launch record that normal admission can reap.
        let _ = self.store.reap_placement(self.id, reserved);
    }
}

pub(crate) struct HostPermit(PlacementTicket);

/// The ordinary waiter lock is the liveness proof even between slot grants.
/// Dropping it (including on process death) lets admission reap the ticket.
pub(crate) struct RetryTicket {
    pub(super) id: u64,
    lock: File,
}

struct BargeReservation {
    _permit: Arc<HostPermit>,
}

impl HostReservation for BargeReservation {}

/// Per-placement state survives the resolver's cancellable wait slices.
#[derive(Default)]
pub(crate) struct PlacementCapacity {
    store: Option<Store>,
    requested: Cell<bool>,
    waiter: RefCell<Option<PlacementTicket>>,
    grant: RefCell<Weak<HostPermit>>,
    error: RefCell<Option<String>>,
}

impl PlacementCapacity {
    pub(crate) fn requested_pool(&self) -> bool {
        self.requested.get() && self.store.is_none()
    }

    pub(crate) fn set_store(&mut self, store: Store) {
        self.store = Some(store);
    }

    pub(crate) fn take_error(&self) -> Option<String> {
        self.error.borrow_mut().take()
    }

    /// Keep crash recovery outside Barge's non-blocking capacity callback.
    pub(crate) fn recover(&self) -> Result<(), String> {
        if let (Some(store), Some(ticket)) = (&self.store, self.waiter.borrow().as_ref()) {
            if !store.placement_queued(ticket)? {
                store.recover_permit_capacity()?;
            }
        }
        Ok(())
    }

    pub(crate) fn adopt(
        &self,
        reservation: Box<dyn HostReservation>,
    ) -> Result<Arc<HostPermit>, String> {
        let permit = self.grant.borrow().upgrade();
        drop(reservation);
        permit.ok_or_else(|| "the platform host reservation was lost".to_owned())
    }
}

impl HostCapacity for PlacementCapacity {
    fn try_reserve(&self) -> Option<Box<dyn HostReservation>> {
        self.requested.set(true);
        let store = self.store.as_ref()?;
        if self.error.borrow().is_some() || crate::budget::admission_expired() {
            return None;
        }
        let mut waiter = self.waiter.borrow_mut();
        match store.try_reserve_placement(&mut waiter) {
            Ok(Some(permit)) => {
                let permit = Arc::new(permit);
                *self.grant.borrow_mut() = Arc::downgrade(&permit);
                Some(Box::new(BargeReservation { _permit: permit }))
            }
            Ok(None) => None,
            Err(error) => {
                *self.error.borrow_mut() = Some(error);
                None
            }
        }
    }
}

pub(crate) enum Admission<'a> {
    Independent(Option<RetryTicket>),
    Joined(&'a JoinedSession),
    Reserved(&'a HostPermit),
}

#[derive(Clone, Copy)]
enum Permit {
    Independent(usize),
    Inherited,
    Reserved,
}

/// Counts once in host admission while any nested build has an open grant.
/// The weak reference never extends the lifetime of a grant.
pub(crate) struct ExecPermits {
    store: Store,
    record: u64,
    active: Mutex<Weak<File>>,
}

struct BorrowTicket<'a> {
    store: &'a Store,
    ticket: Option<(u64, File)>,
}

pub(super) struct PermitLocks {
    _admission: timing::AdmissionLock,
    _internal: Option<timing::AdmissionLock>,
}

impl Drop for BorrowTicket<'_> {
    fn drop(&mut self) {
        if self.ticket.take().is_some() {
            // Dropping the lock cancels immediately. Reap now if admission
            // is free, or let the next admission do it under that same lock.
            let _ = self.store.reap_borrow_tickets();
        }
    }
}

impl PermitController for ExecPermits {
    fn borrow(&self, _: u64, wait: &BorrowWait<'_>) -> Result<PermitGrant, PermitDenial> {
        let mut ticket = BorrowTicket {
            store: &self.store,
            ticket: None,
        };
        loop {
            wait.check()?;
            match self.try_grant(&mut ticket, wait) {
                Ok(Some(permit)) => return Ok(Box::new(permit)),
                Ok(None) => wait.wait()?,
                Err(error) => {
                    eprintln!("oxide: cannot admit an exec build permit: {error}");
                    return Err(PermitDenial::Unavailable);
                }
            }
        }
    }
}

impl ExecPermits {
    fn try_grant(
        &self,
        ticket: &mut BorrowTicket<'_>,
        wait: &BorrowWait<'_>,
    ) -> Result<Option<Arc<File>>, String> {
        // A live grant can share immediately, even during another admission.
        if let Some(active) = self.active_permit()? {
            return Ok(Some(active));
        }
        if let Some((id, _)) = &ticket.ticket {
            if self.store.queued_behind_live_ticket(*id)?.is_some() {
                return Ok(None);
            }
        }
        let mut queue = self.store.prepare_permit_queue()?;
        let enqueued = ticket.ticket.is_none();
        let id = match ticket.ticket.as_ref() {
            Some((id, _)) => *id,
            None => Store::plan_waiter(&mut queue.state)?,
        };
        let waiting = (enqueued || !queue.dead.is_empty())
            .then(|| self.store.stage_state(&queue.state))
            .transpose()?;
        let granted = if queue.active < self.store.max_active {
            let mut next = queue.state.clone();
            next.tickets.retain(|ticket| ticket.id != id);
            Some(self.store.stage_state(&next)?)
        } else {
            None
        };
        let Some(locks) = self.store.try_admission_gates()? else {
            return Ok(None);
        };
        // A second borrower may have published a shared grant while this
        // thread was preparing its own turn.
        if let Some(active) = self.active_permit()? {
            return Ok(Some(active));
        }
        if !queue.still_current(&self.store.control)? || wait.check().is_err() {
            return Ok(None);
        }
        if enqueued {
            self.store.check_waiter_pool()?;
            ticket.ticket = Some((id, self.store.take_waiter_lock(id, false)?));
        }
        let eligible = self.store.queue_position(&queue.state, id)?.is_none();
        let permit_current =
            granted.is_some() && eligible && permit_snapshot_still_current(&queue.watch)?;
        if let Some(granted) = granted.filter(|_| permit_current) {
            let Probe::Free(marker) = probe_lock(
                &exec_permit_path(&self.store.control, self.record, "borrowed"),
                true,
            )?
            else {
                return Err("the exec build permit marker is unexpectedly held".to_owned());
            };
            let permit = Arc::new(marker);
            let published = Store::publish_staged_state(granted)?;
            *self
                .active
                .lock()
                .map_err(|_| "exec build permit state is poisoned")? = Arc::downgrade(&permit);
            drop(locks);
            Store::sync_published(published)?;
            ticket.ticket.take();
            self.store.remove_waiter_files(id)?;
            self.store.remove_dead_waiter_files(queue.dead);
            return Ok(Some(permit));
        }
        let published = waiting.map(Store::publish_staged_state).transpose()?;
        let recover = queue.active >= self.store.max_active && eligible;
        drop(locks);
        if let Some(published) = published {
            Store::sync_published(published)?;
        }
        self.store.remove_dead_waiter_files(queue.dead);
        if recover {
            struct RestoreDeadline(Option<std::time::Instant>);
            impl Drop for RestoreDeadline {
                fn drop(&mut self) {
                    oxide_storage::lease::set_admission_deadline(self.0);
                }
            }
            let _restore = RestoreDeadline(oxide_storage::lease::admission_deadline());
            oxide_storage::lease::set_admission_deadline(wait.deadline());
            self.store.recover_permit_capacity()?;
        }
        Ok(None)
    }

    fn active_permit(&self) -> Result<Option<Arc<File>>, String> {
        Ok(self
            .active
            .lock()
            .map_err(|_| "exec build permit state is poisoned")?
            .upgrade())
    }
}

/// How long a command waits for a marker it owns when a read-only probe holds
/// it. A held marker that stays held past this bound is still refused.
const YIELD_MARKER_WAIT: Duration = Duration::from_secs(2);
const YIELD_MARKER_POLL: Duration = Duration::from_millis(5);

/// Take a marker lock this command owns. A read-only `oxide status` probe can
/// hold the lock for an instant, so a held marker is refused only once it has
/// stayed held past `wait`.
fn take_marker(path: &std::path::Path, wait: Duration, poll: Duration) -> Result<File, String> {
    let started = Instant::now();
    loop {
        match probe_lock(path, true)? {
            Probe::Free(marker) => return Ok(marker),
            Probe::Held if started.elapsed() < wait => std::thread::sleep(poll),
            Probe::Held | Probe::Missing => {
                return Err("the exec yield marker is unexpectedly held".to_owned())
            }
        }
    }
}

impl Store {
    /// The exec tool has started and its group is recorded. Its slot and
    /// writer custody stay held while the separate host permit is yielded.
    pub(crate) fn yield_exec_permit(&self, lease: &mut Lease) -> Result<(), String> {
        let marker = take_marker(
            &exec_permit_path(&self.control, lease.record, "yielded"),
            YIELD_MARKER_WAIT,
            YIELD_MARKER_POLL,
        )?;
        lease.yielded_permit = Some(marker);
        Ok(())
    }

    pub(crate) fn exec_permits(&self, lease: &Lease) -> ExecPermits {
        ExecPermits {
            store: self.clone(),
            record: lease.record,
            active: Mutex::new(Weak::new()),
        }
    }

    fn try_admission_gates(&self) -> Result<Option<PermitLocks>, String> {
        let try_lock = |control: &Path| -> Result<Option<timing::AdmissionLock>, String> {
            let file = open_admission_file(control)?
                .ok_or_else(|| format!("{} does not exist", control.display()))?;
            try_admission(control, file)
        };

        let internal = if let Some(sibling) = self.sibling.as_ref().filter(|s| s.barrier) {
            let Some(internal) = try_lock(&sibling.control)? else {
                return Ok(None);
            };
            Some(internal)
        } else {
            None
        };
        let Some(admission) = try_lock(&self.control)? else {
            return Ok(None);
        };
        Ok(Some(PermitLocks {
            _admission: admission,
            _internal: internal,
        }))
    }

    /// Wait without retaining either gate between attempts. A busy removable
    /// gate must not prevent the internal pool from making progress.
    pub(super) fn admission_gates(&self) -> Result<PermitLocks, String> {
        if !self.sibling.as_ref().is_some_and(|sibling| sibling.barrier) {
            return Ok(PermitLocks {
                _admission: lock_admission(&self.control)?,
                _internal: None,
            });
        }
        let mut acquired = None;
        crate::budget::lock_with("admission", || {
            acquired = self.try_admission_gates()?;
            Ok(acquired.is_some())
        })?;
        Ok(acquired.expect("a successful admission attempt holds both gates"))
    }

    fn try_reserve_placement(
        &self,
        pending: &mut Option<PlacementTicket>,
    ) -> Result<Option<HostPermit>, String> {
        if let Some(ticket) = pending.as_ref() {
            if self.placement_queued(ticket)? {
                return Ok(None);
            }
        }
        let mut queue = self.prepare_permit_queue()?;
        let enqueued = pending.is_none();
        let (id, sibling_waiter_through) = match pending {
            Some(ticket) => (ticket.id, ticket.sibling_waiter_through),
            None => (
                Self::plan_waiter(&mut queue.state)?,
                queue
                    .sibling_state()
                    .and_then(|state| state.tickets.last())
                    .map(|ticket| ticket.id),
            ),
        };
        let waiting = (enqueued || !queue.dead.is_empty())
            .then(|| self.stage_state(&queue.state))
            .transpose()?;
        let granted = if queue.active < self.max_active {
            let mut next = queue.state.clone();
            if next.records.len() >= MAX_RECORDS {
                None
            } else {
                next.records.push(placement_record(id));
                Some(self.stage_state(&next)?)
            }
        } else {
            None
        };
        let Some(locks) = self.try_admission_gates()? else {
            return Ok(None);
        };
        // Placement also snapshots the other queue during internal fallback.
        // Keep the internal-first order used by a removable route.
        let removable = if let Some(sibling) = self.sibling.as_ref().filter(|s| !s.barrier) {
            if let Some(file) = open_admission_file(&sibling.control)? {
                let Some(lock) = try_admission(&sibling.control, file)? else {
                    return Ok(None);
                };
                Some(lock)
            } else {
                None
            }
        } else {
            None
        };
        if crate::budget::admission_expired() || !queue.still_current(&self.control)? {
            return Ok(None);
        }
        if enqueued {
            self.check_waiter_pool()?;
            let lock = self.take_waiter_lock(id, false)?;
            *pending = Some(PlacementTicket {
                store: self.clone(),
                id,
                sibling_waiter_through,
                waiter: Some(lock),
                reservation: None,
            });
        }
        let eligible = queue.active < self.max_active
            && self.queue_position(&queue.state, id)?.is_none()
            && !self.earlier_sibling_waiter(queue.sibling_state(), sibling_waiter_through)?
            && permit_snapshot_still_current(&queue.watch)?;
        let published = if eligible {
            let granted = granted.ok_or("Oxide control state reached its record limit")?;
            self.check_waiter_pool()?;
            let Probe::Free(lock) = probe_lock(&self.lock_path(id), true)? else {
                return Err("a new Oxide host reservation lock is unexpectedly held".to_owned());
            };
            pending
                .as_mut()
                .ok_or("missing placement ticket")?
                .reservation = Some(lock);
            let published = Self::publish_staged_state(granted)?;
            // The slotless record now counts as the permit. The ticket keeps
            // its ID for storage but no longer queues for host capacity.
            self.set_ticket_blocked(id, true)?;
            Some(published)
        } else {
            waiting.map(Self::publish_staged_state).transpose()?
        };
        drop(removable);
        drop(locks);
        if let Some(published) = published {
            Self::sync_published(published)?;
        }
        self.remove_dead_waiter_files(queue.dead);
        Ok(if eligible {
            pending.take().map(HostPermit)
        } else {
            None
        })
    }

    fn prepare_permit_queue(&self) -> Result<PermitQueue, String> {
        let (mut state, stamp) = self.stamped_writer_state()?;
        let dead = self.prepare_dead_waiters(&mut state)?;
        let sibling = self.sibling_snapshot()?;
        let mut watch = PermitWatch::default();
        let active = self.watch_host_permits(&state, sibling.as_ref(), &mut watch)?;
        Ok(PermitQueue {
            state: fenced_state(state, WRITER_GENERATION)?,
            stamp,
            sibling,
            dead,
            active,
            watch,
        })
    }

    fn watch_host_permits(
        &self,
        state: &State,
        sibling: Option<&SiblingSnapshot>,
        watch: &mut PermitWatch,
    ) -> Result<usize, String> {
        let local = count_host_permits(&self.control, &state.records, |path| watch.held(path))?;
        let other = sibling.map_or(Ok(0), |sibling| {
            count_host_permits(&sibling.control, &sibling.state.records, |path| {
                watch.held(path)
            })
        })?;
        Ok(local + other)
    }

    pub(super) fn sibling_snapshot(&self) -> Result<Option<SiblingSnapshot>, String> {
        self.sibling
            .as_ref()
            .map(|sibling| {
                let (state, stamp) = read_stamped_control(&sibling.control).map_err(|error| {
                    format!("the other pool's record state is unreadable: {error}")
                })?;
                Ok(SiblingSnapshot {
                    control: sibling.control.clone(),
                    state,
                    stamp,
                })
            })
            .transpose()
    }

    fn placement_queued(&self, ticket: &PlacementTicket) -> Result<bool, String> {
        Ok(self.queued_behind_live_ticket(ticket.id)?.is_some()
            || self.earlier_sibling_waiter(
                self.checked_sibling_state()?.as_ref(),
                ticket.sibling_waiter_through,
            )?)
    }

    fn earlier_sibling_waiter(
        &self,
        state: Option<&State>,
        through: Option<u64>,
    ) -> Result<bool, String> {
        let (Some(state), Some(through), Some(sibling)) = (state, through, &self.sibling) else {
            return Ok(false);
        };
        let store = self.view(&sibling.control);
        for ticket in state
            .tickets
            .iter()
            .take_while(|ticket| ticket.id <= through)
        {
            if !store.is_ticket_blocked(ticket.id)?
                && matches!(observe_lock(&store.ticket_path(ticket.id))?, Probe::Held)
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn recover_permit_capacity(&self) -> Result<(), String> {
        let queue = self.prepare_permit_queue()?;
        if queue.active >= self.max_active {
            self.recover_for_slot(&queue.state, queue.stamp.as_ref())?;
        }
        Ok(())
    }

    fn reap_placement(&self, id: u64, reserved: bool) -> Result<(), String> {
        let removed = self.try_reap_permit_queue(reserved.then_some(id))?;
        if removed {
            match fs::remove_file(self.lock_path(id)) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                    return Err(error.to_string());
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn reap_borrow_tickets(&self) -> Result<(), String> {
        self.try_reap_permit_queue(None)?;
        Ok(())
    }

    fn try_reap_permit_queue(&self, placement: Option<u64>) -> Result<bool, String> {
        let (mut state, stamp) = self.stamped_writer_state()?;
        let dead = self.prepare_dead_waiters(&mut state)?;
        let before = state.records.len();
        state
            .records
            .retain(|record| Some(record.id) != placement || !is_placement_permit(record));
        let removed = state.records.len() != before;
        if dead.is_empty() && !removed {
            return Ok(false);
        }
        let staged = self.stage_state(&fenced_state(state, WRITER_GENERATION)?)?;
        let Some(locks) = self.try_admission_gates()? else {
            return Ok(false);
        };
        if !control_io::control_still_current(&self.control, stamp.as_ref())? {
            return Ok(false);
        }
        let published = Self::publish_staged_state(staged)?;
        drop(locks);
        Self::sync_published(published)?;
        self.remove_dead_waiter_files(dead);
        Ok(removed)
    }

    /// Lease this checkout's slot, waiting in FIFO order, excluding any shared
    /// record IDs that the freshness gate already refused for this command.
    /// Ctrl-C while waiting cancels without touching any slot.
    /// `share` allows taking another checkout's idle compatible slot.
    /// `label` names the holder in `oxide status` (`exec <program>`).
    #[allow(
        clippy::too_many_arguments,
        reason = "Extends acquire with per-command freshness exclusions"
    )]
    pub(crate) fn acquire_excluding(
        &self,
        key: &SlotKey,
        profile: Profile,
        share: bool,
        excluded_shared: &BTreeSet<u64>,
        label: Option<&str>,
        waits: &mut WaitAccounting,
        admission: Admission<'_>,
    ) -> Result<Acquired, String> {
        let _cost = front::track();
        let _timing = timing::span(timing::Phase::Lease);
        let max_active = self.max_active;
        let retain_place = matches!(admission, Admission::Independent(_));
        // Try a direct claim before registering for FIFO admission. A direct
        // claim of an existing slot parks a ticket in the claim itself.
        let try_direct = match &admission {
            Admission::Independent(None) | Admission::Joined(_) => {
                #[cfg(test)]
                let forced_registration = REGISTRATION_CHURN_TEST.get() > 0;
                #[cfg(not(test))]
                let forced_registration = false;
                !forced_registration
            }
            _ => false,
        };
        if try_direct {
            if crate::budget::admission_expired() {
                return Ok(Acquired::AdmissionExpired);
            }
            if let Some(signal) = process::received_signal() {
                return Ok(Acquired::Interrupted(signal));
            }
            let (direct_permit, direct_joined) = match admission {
                Admission::Independent(None) => (Permit::Independent(max_active), None),
                Admission::Joined(joined) => (Permit::Inherited, Some(joined)),
                _ => unreachable!(),
            };
            let attempting = timing::span(timing::Phase::Lease);
            let attempt_started = Instant::now();
            let direct = direct_joined
                .map_or(Ok(()), JoinedSession::check_live)
                .and_then(|()| {
                    self.attempt_with_permit(SlotAttempt {
                        ticket: None,
                        retain_place,
                        key,
                        profile,
                        permit: direct_permit,
                        label,
                        share,
                        excluded_shared,
                        artifact_wait: None,
                        lease_retries: 0,
                    })
                });
            match direct {
                Ok(Ok(mut lease)) => {
                    timing::attempt(false, attempt_started.elapsed());
                    drop(attempting);
                    if let (Some(artifacts), Some(graph)) = (&key.checkout_artifacts, &key.graph) {
                        lease.artifact_writer = self.note_artifact_writer(&lease, artifacts, graph);
                    }
                    if crate::budget::admission_expired() {
                        let origin = lease.prior.unchanged();
                        self.release(lease, origin)?;
                        return Ok(Acquired::AdmissionExpired);
                    }
                    return Ok(Acquired::Lease(lease));
                }
                Ok(Err(_)) => {
                    // Contended, blocked, or saw churn: register a FIFO ticket
                    // and enter the ordinary wait loop below.
                    drop(attempting);
                }
                Err(error) => {
                    drop(attempting);
                    if crate::budget::admission_expired() {
                        return Ok(Acquired::AdmissionExpired);
                    }
                    if let Some(signal) = process::received_signal() {
                        return Ok(Acquired::Interrupted(signal));
                    }
                    return Err(error);
                }
            }
        }
        let mut churn_requeues = 0;
        let register = |already_admitted,
                        churn_requeues: &mut usize|
         -> Result<Result<(u64, File), Acquired>, String> {
            loop {
                match self.register_waiter(already_admitted) {
                    Ok(Some(ticket)) => return Ok(Ok(ticket)),
                    Ok(None) => {
                        *churn_requeues += 1;
                        if *churn_requeues > 3 {
                            return Err(
                                "the pool or queue kept changing while preparing a slot".to_owned()
                            );
                        }
                        waits.observe(&Wait::Churn, max_active, Instant::now());
                        std::thread::sleep(crate::budget::clamp(WAIT_POLL));
                        waits.stop(Instant::now());
                    }
                    Err(error) => {
                        if crate::budget::admission_expired() {
                            return Ok(Err(Acquired::AdmissionExpired));
                        }
                        if let Some(signal) = process::received_signal() {
                            return Ok(Err(Acquired::Interrupted(signal)));
                        }
                        return Err(error);
                    }
                }
            }
        };
        let mut register = register;
        let (ticket, mut permit, joined, waiter_lock) = match admission {
            Admission::Independent(retry) => {
                let (id, lock) = if let Some(retry) = retry {
                    let ready = self.set_retry_blocked(&retry, false);
                    if crate::budget::admission_expired() {
                        return Ok(Acquired::AdmissionExpired);
                    }
                    if let Some(signal) = process::received_signal() {
                        return Ok(Acquired::Interrupted(signal));
                    }
                    ready?;
                    (retry.id, retry.lock)
                } else {
                    match register(false, &mut churn_requeues)? {
                        Ok(ticket) => ticket,
                        Err(outcome) => return Ok(outcome),
                    }
                };
                (id, Permit::Independent(max_active), None, Some(lock))
            }
            Admission::Joined(joined) => {
                let (id, lock) = match register(true, &mut churn_requeues)? {
                    Ok(ticket) => ticket,
                    Err(outcome) => return Ok(outcome),
                };
                (id, Permit::Inherited, Some(joined), Some(lock))
            }
            Admission::Reserved(HostPermit(reserved)) => {
                if reserved.store.control != self.control {
                    return Err("the platform host permit belongs to another pool".to_owned());
                }
                (reserved.id, Permit::Reserved, None, None)
            }
        };
        // The sleep behind the last blocked attempt. It ends when the next
        // attempt starts, exactly where the `waited` accounting ends it.
        let mut sleeping = None;
        let mut artifact_wait: Option<ArtifactWait> = None;
        loop {
            // End the polling interval before doing any admission work. A
            // slow attempt that finally grants must count as work, even
            // when the preceding attempt found the queue or host limit full.
            waits.stop(Instant::now());
            drop(sleeping.take());
            if crate::budget::admission_expired() {
                self.remove_ticket(ticket)?;
                return Ok(Acquired::AdmissionExpired);
            }
            if let Some(signal) = process::received_signal() {
                self.remove_ticket(ticket)?;
                return Ok(Acquired::Interrupted(signal));
            }
            let attempting = timing::span(timing::Phase::Lease);
            let attempt_started = Instant::now();
            let attempt = joined
                .map_or(Ok(()), JoinedSession::check_live)
                .and_then(|()| {
                    self.poll_slot(SlotAttempt {
                        ticket: Some(ticket),
                        retain_place,
                        key,
                        profile,
                        permit,
                        label,
                        share,
                        excluded_shared,
                        artifact_wait,
                        lease_retries: 0,
                    })
                });
            let blocked = matches!(attempt, Ok(Err(_)));
            if blocked {
                attempting.rename(timing::Phase::AdmissionPoll);
            }
            timing::attempt(blocked, attempt_started.elapsed());
            drop(attempting);
            match attempt {
                // A failed attempt still ends this command's wait: the ticket
                // must not outlive it, or every later command queues behind a
                // dead ticket (oxide#337).
                Err(error) => {
                    self.remove_ticket(ticket)?;
                    if crate::budget::admission_expired() {
                        return Ok(Acquired::AdmissionExpired);
                    }
                    if let Some(signal) = process::received_signal() {
                        return Ok(Acquired::Interrupted(signal));
                    }
                    return Err(error);
                }
                Ok(Ok(mut lease)) => {
                    if let (Some(artifacts), Some(graph)) = (&key.checkout_artifacts, &key.graph) {
                        lease.artifact_writer = self.note_artifact_writer(&lease, artifacts, graph);
                    }
                    if retain_place && lease.reused {
                        lease.retry_ticket = Some(RetryTicket {
                            id: ticket,
                            lock: waiter_lock.expect("an independent ticket has its own lock"),
                        });
                    } else {
                        // The grant removed the ticket from control state.
                        self.remove_waiter_files(ticket)?;
                    }
                    if crate::budget::admission_expired() {
                        // The window closed while this attempt ran: the lease
                        // goes straight back and no child starts.
                        let origin = lease.prior.unchanged();
                        self.release(lease, origin)?;
                        return Ok(Acquired::AdmissionExpired);
                    }
                    return Ok(Acquired::Lease(lease));
                }
                Ok(Err(wait)) => {
                    if matches!(wait, Wait::Churn) {
                        churn_requeues += 1;
                        if churn_requeues > 3 {
                            self.remove_ticket(ticket)?;
                            return Err(
                                "the pool or queue kept changing while preparing a slot".to_owned()
                            );
                        }
                    }
                    if matches!(permit, Permit::Reserved) {
                        // Storage could not take over yet. Let other builds
                        // have the permit while retaining this wait ticket.
                        permit = Permit::Independent(max_active);
                    }
                    let now = Instant::now();
                    let mut poll = WAIT_POLL;
                    if let Wait::ArtifactWriter { record, .. } = &wait {
                        let preference = artifact_wait.get_or_insert_with(|| ArtifactWait {
                            deadline: ArtifactWait::deadline(now),
                            record: *record,
                        });
                        preference.record = *record;
                        poll = poll.min(preference.deadline.saturating_duration_since(now));
                    }
                    sleeping = Some(timing::span(wait.timing_phase()));
                    waits.observe(&wait, max_active, now);
                    std::thread::sleep(crate::budget::clamp(poll));
                }
            }
        }
    }

    /// Record that Cargo is about to start. A crash from here until
    /// [`Store::mark_running`] leaves the slot held for explicit recovery:
    /// Cargo's group may exist but is not recorded. Advancing the use counter
    /// untrusts the slot's origin until release records a new one; the gate
    /// has already refreshed this checkout's differing files, so a retry here
    /// is safe under Cargo's own checks.
    pub fn mark_spawning(&self, lease: &Lease) -> Result<(), String> {
        self.publish_update(
            Gate::Ordinary,
            |state| {
                if let Some(ticket) = &lease.retry_ticket {
                    state.tickets.retain(|entry| entry.id != ticket.id);
                }
                let index = state
                    .records
                    .iter()
                    .position(|record| record.id == lease.record)
                    .ok_or("Oxide slot record disappeared")?;
                state.records[index].phase = Phase::Spawning;
                state.records[index].process_group = None;
                state.touch(index)
            },
            |()| Ok(None),
        )?;
        if let Some(ticket) = &lease.retry_ticket {
            self.remove_waiter_files(ticket.id)?;
        }
        Ok(())
    }

    pub fn mark_running(&self, lease: &Lease, group: i32) -> Result<(), String> {
        self.update_record(lease.record, |record| {
            record.phase = Phase::Running;
            record.process_group = Some(group);
        })
    }

    /// One admission attempt inside this command's wait ticket: report the
    /// reason it must wait, or take the slot and return its lease.
    #[cfg(test)]
    pub(super) fn attempt(
        &self,
        ticket: u64,
        key: &SlotKey,
        profile: Profile,
        independent_limit: Option<usize>,
        share: bool,
        label: Option<&str>,
    ) -> Result<Result<Lease, Wait>, String> {
        let excluded = BTreeSet::new();
        self.attempt_excluding(
            ticket,
            key,
            profile,
            independent_limit,
            share,
            &excluded,
            label,
        )
    }

    #[cfg(test)]
    #[allow(
        clippy::too_many_arguments,
        reason = "Test entry point mirroring attempt with excluded shared records"
    )]
    pub(super) fn attempt_excluding(
        &self,
        ticket: u64,
        key: &SlotKey,
        profile: Profile,
        independent_limit: Option<usize>,
        share: bool,
        excluded_shared: &BTreeSet<u64>,
        label: Option<&str>,
    ) -> Result<Result<Lease, Wait>, String> {
        let _cost = front::track();
        let permit = independent_limit.map_or(Permit::Inherited, Permit::Independent);
        self.attempt_with_permit(SlotAttempt {
            ticket: Some(ticket),
            retain_place: false,
            key,
            profile,
            permit,
            label,
            share,
            excluded_shared,
            artifact_wait: None,
            lease_retries: 0,
        })
    }

    #[cfg(test)]
    pub(super) fn attempt_direct(
        &self,
        key: &SlotKey,
        profile: Profile,
        independent_limit: Option<usize>,
    ) -> Result<Result<Lease, Wait>, String> {
        let _cost = front::track();
        let excluded = BTreeSet::new();
        let permit = independent_limit.map_or(Permit::Inherited, Permit::Independent);
        self.attempt_with_permit(SlotAttempt {
            ticket: None,
            retain_place: false,
            key,
            profile,
            permit,
            label: None,
            share: false,
            excluded_shared: &excluded,
            artifact_wait: None,
            lease_retries: 0,
        })
    }

    #[cfg(test)]
    pub(super) fn poll_host(
        &self,
        ticket: u64,
        key: &SlotKey,
    ) -> Result<Result<Lease, Wait>, String> {
        let excluded = BTreeSet::new();
        self.poll_slot(SlotAttempt {
            ticket: Some(ticket),
            retain_place: false,
            key,
            profile: Profile::Quick,
            permit: Permit::Independent(self.max_active),
            label: None,
            share: false,
            excluded_shared: &excluded,
            artifact_wait: None,
            lease_retries: 0,
        })
    }

    fn poll_slot(&self, attempt: SlotAttempt<'_>) -> Result<Result<Lease, Wait>, String> {
        if attempt.independent_limit().is_some() {
            if let Some(ticket) = attempt.ticket {
                if let Some(wait) = self.queued_behind_live_ticket(ticket)? {
                    return Ok(Err(wait));
                }
            }
        }
        self.attempt_with_permit(attempt)
    }

    fn attempt_with_permit(
        &self,
        mut attempt: SlotAttempt<'_>,
    ) -> Result<Result<Lease, Wait>, String> {
        let SlotAttempt {
            ticket,
            key,
            profile,
            ..
        } = attempt;
        // Preparation may race a return, another permit, or a ledger update.
        // Every retry starts from fresh control and pool state.
        let started = Instant::now();
        let state_path = self.control.join("state.json");
        loop {
            let (original, readiness) = match self.check_slot_readiness(&attempt, &state_path)? {
                Readiness::Wait(wait) => return Ok(Err(wait)),
                Readiness::Ready(state, readiness) => (state, readiness),
                Readiness::Retry => {
                    if ticket.is_none() {
                        return Ok(Err(Wait::Churn));
                    }
                    if Self::slot_retry_wait(started)? {
                        return Ok(Err(Wait::Churn));
                    }
                    if attempt.independent_limit().is_some() {
                        if let Some(ticket) = ticket {
                            if let Some(wait) = self.queued_behind_live_ticket(ticket)? {
                                return Ok(Err(wait));
                            }
                        }
                    }
                    continue;
                }
            };
            let mut state = original.clone();
            let snapshot = snapshot(&self.pool)
                .map_err(|error| lease_error("cannot read the pool", &error))?;
            let view = LedgerView {
                store_id: snapshot.store_id,
                backend: snapshot.backend,
                cap_bytes: snapshot.cap_bytes,
                reconciliation_blocked: false,
                slots: snapshot.slots,
            };
            let (selection, request, claim) = {
                let _selection = front::span(front::Phase::Selection);
                let selection = self.choose_slot(&mut state, &attempt, &view);
                let prepared = selection
                    .as_ref()
                    .ok()
                    .filter(|choice| choice.wait.is_none())
                    .map(|choice| {
                        let needs_new_slot = !choice.existing.is_some_and(|index| {
                            self.record_has_slot(&state.records[index], &view)
                        });
                        let folders = if needs_new_slot {
                            self.slot_folders(&state, key, &view)
                        } else {
                            Vec::new()
                        };
                        let holder_id = match ticket {
                            Some(id) => id,
                            None => state.take_id()?,
                        };
                        let direct_waiter =
                            (attempt.retain_place && ticket.is_none() && !needs_new_slot)
                                .then_some(holder_id);
                        if let Some(id) = direct_waiter {
                            Self::push_waiter(&mut state, id)?;
                        }
                        let holder = format!("oxide-{}-{holder_id}", std::process::id());
                        let claim = self.prepare_claim(
                            &mut state,
                            &attempt,
                            choice.existing,
                            &holder,
                            direct_waiter,
                        )?;
                        let request = self.lease_request(
                            key,
                            profile,
                            claim.id,
                            holder,
                            folders,
                            choice.replace.as_ref(),
                        )?;
                        Ok::<_, String>((request, claim))
                    })
                    .transpose()?;
                match prepared {
                    Some((request, claim)) => (selection, Some(request), Some(claim)),
                    None => (selection, None, None),
                }
            };
            let released_placement = if matches!(attempt.permit, Permit::Reserved) {
                let mut released = original.clone();
                Self::remove_placement_for_slot(&mut released, &attempt)?;
                Some(self.stage_state(&released)?)
            } else {
                None
            };
            let mut plan = SlotPlan {
                original: &original,
                readiness,
                permit_watch: PermitWatch::default(),
                claim,
                released_placement,
                selection,
                reserve: request.as_ref().and_then(|request| request.reserve_bytes),
            };
            #[cfg(test)]
            CHURN_TEST.with(|count| {
                let remaining = count.get();
                if remaining > 0 {
                    count.set(remaining - 1);
                    let state = self.load().expect("read test control state");
                    self.save(&state).expect("replace test control state");
                    CHURN_BOUND_TEST.set(true);
                }
            });
            #[cfg(test)]
            BEFORE_SLOT_RECHECK.with(|hook| {
                if let Some(hook) = hook.take() {
                    hook();
                }
            });
            let decided = with_current_lease_prioritizing(
                &self.pool,
                &view,
                request.as_ref(),
                || self.throwaway_checkouts(&original),
                || {
                    if attempt.independent_limit().is_some() {
                        plan.readiness.active = self.watch_host_permits(
                            plan.original,
                            plan.readiness.sibling.as_ref(),
                            &mut plan.permit_watch,
                        )?;
                    }
                    Ok::<_, String>(plan)
                },
                |plan, grant| self.commit_slot_attempt(&attempt, plan?, &state_path, grant),
            )
            .map_err(|error| lease_error("cannot lease a slot", &error))?;
            match decided.transpose()?.flatten() {
                Some(DecidedAttempt::Wait(wait, published)) => {
                    if let Some(published) = published {
                        Self::sync_published(published)?;
                    }
                    return Ok(Err(wait));
                }
                Some(DecidedAttempt::Granted(granted)) => {
                    if let Some(result) = self.finish_slot_attempt(&attempt, granted)? {
                        return Ok(result);
                    }
                    if matches!(attempt.permit, Permit::Reserved) {
                        attempt.permit = Permit::Independent(self.max_active);
                    }
                    attempt.lease_retries += 1;
                }
                None => {}
            }
            if ticket.is_none() {
                return Ok(Err(Wait::Churn));
            }
            if Self::slot_retry_wait(started)? {
                return Ok(Err(Wait::Churn));
            }
            if attempt.independent_limit().is_some() {
                if let Some(ticket) = ticket {
                    if let Some(wait) = self.queued_behind_live_ticket(ticket)? {
                        return Ok(Err(wait));
                    }
                }
            }
        }
    }

    // Bound each churn attempt; budgeted commands retain the original 120s
    // backstop as well as their admission deadline.
    fn slot_retry_wait(started: Instant) -> Result<bool, String> {
        #[cfg(test)]
        let simulated = CHURN_BOUND_TEST.replace(false) && SIMULATE_BOUND_TEST.get();
        if crate::budget::admission_expired() {
            return Err("the admission budget expired while preparing a slot".to_owned());
        }
        if process::received_signal().is_some() {
            return Err("interrupted while preparing an Oxide slot".to_owned());
        }
        #[cfg(test)]
        let elapsed = started.elapsed() >= crate::budget::UNBUDGETED_LOCK_BOUND || simulated;
        #[cfg(not(test))]
        let elapsed = started.elapsed() >= crate::budget::UNBUDGETED_LOCK_BOUND;
        if elapsed {
            if crate::budget::admission_deadline().is_some() {
                return Err("the pool or queue kept changing while preparing a slot".to_owned());
            }
            return Ok(true);
        }
        std::thread::sleep(crate::budget::clamp(Duration::from_millis(10)));
        Ok(false)
    }

    fn check_slot_readiness(
        &self,
        attempt: &SlotAttempt<'_>,
        state_path: &Path,
    ) -> Result<Readiness, String> {
        let (mut state, stamp) = self.stamped_writer_state()?;
        // A brand-new pool without an initialized writer-generation fence falls
        // back to `register_waiter` once to stamp `WRITER_GENERATION`.
        if attempt.ticket.is_none() && state.minimum_writer_generation != Some(WRITER_GENERATION) {
            return Ok(Readiness::Wait(Wait::Churn));
        }
        let dead = self.prepare_dead_waiters(&mut state)?;
        let mut cleaning = state
            .cleans
            .iter()
            .any(|clean| clean.checkout == attempt.key.checkout);
        let queue =
            self.slot_queue_position(&state, attempt.ticket, attempt.independent_limit())?;
        let sibling = if queue.is_none()
            && !cleaning
            && (attempt.independent_limit().is_some()
                || self.sibling.as_ref().is_some_and(|s| s.barrier))
        {
            self.sibling_snapshot()?
        } else {
            None
        };
        let mut active = 0;
        if let Some(sibling) = &sibling {
            if self.sibling.as_ref().is_some_and(|s| s.barrier) {
                let other_store = self.view(&sibling.control);
                cleaning = other_store.clean_live(&sibling.state, &attempt.key.checkout)?;
            }
            if attempt.independent_limit().is_some() && !cleaning {
                active = sibling.active()?;
            }
        }
        if queue.is_none() && !cleaning {
            if self.recover_for_slot(&state, stamp.as_ref())? {
                return Ok(Readiness::Retry);
            }
            if attempt.independent_limit().is_some() {
                active += host_permit_count(&self.control, &state.records)?;
            }
        }
        let readiness = SlotReadiness {
            stamp,
            sibling,
            cleaning,
            active,
        };
        let capacity = readiness.capacity_wait(attempt.independent_limit());
        let unblocking = attempt.independent_limit().is_some()
            && (attempt.artifact_wait.is_none() || attempt.artifact_wait_expired())
            && queue.is_none()
            && !cleaning
            && capacity.is_none()
            && attempt
                .ticket
                .map(|ticket| self.is_ticket_blocked(ticket))
                .transpose()?
                .unwrap_or(false);
        if queue.is_none() && !cleaning && capacity.is_none() && dead.is_empty() && !unblocking {
            return Ok(Readiness::Ready(state, readiness));
        }
        // A direct uncontended attempt never mutates `state.json` on a block or
        // dead-waiter cleanup: fall back to `register_waiter` cleanly.
        if attempt.ticket.is_none() {
            let wait = queue
                .or_else(|| cleaning.then_some(Wait::Clean))
                .or(capacity)
                .unwrap_or(Wait::Churn);
            return Ok(Readiness::Wait(wait));
        }

        let release_placement = matches!(attempt.permit, Permit::Reserved) && cleaning;
        if release_placement {
            Self::remove_placement_for_slot(&mut state, attempt)?;
        }
        let update = (!dead.is_empty() || release_placement)
            .then(|| self.stage_state(&state))
            .transpose()?;
        #[cfg(test)]
        HOST_CHURN_TEST.with(|count| {
            if capacity.is_some() && count.get() > 0 {
                count.set(count.get() - 1);
                let state = self.load().expect("read host test state");
                self.save(&state).expect("replace host test state");
                CHURN_BOUND_TEST.set(true);
            }
        });
        let admission = self.admission_gates()?;
        if !readiness.still_current(state_path)? {
            return Ok(Readiness::Retry);
        }
        let waiting = self
            .slot_queue_position(&state, attempt.ticket, attempt.independent_limit())?
            .or_else(|| cleaning.then_some(Wait::Clean))
            .or(capacity);
        let published = update.map(Self::publish_staged_state).transpose()?;
        if matches!(waiting, Some(Wait::Clean)) {
            if let Some(ticket) = attempt.ticket {
                self.set_ticket_blocked(ticket, true)?;
            }
        } else if waiting.is_none() && unblocking {
            if let Some(ticket) = attempt.ticket {
                self.set_ticket_blocked(ticket, false)?;
            }
        }
        drop(admission);
        if let Some(published) = published {
            Self::sync_published(published)?;
        }
        self.remove_dead_waiter_files(dead);
        Ok(waiting.map_or(Readiness::Retry, Readiness::Wait))
    }

    fn commit_slot_attempt(
        &self,
        attempt: &SlotAttempt<'_>,
        plan: SlotPlan<'_>,
        state_path: &Path,
        grant: Option<PreparedGrant<'_>>,
    ) -> Result<Option<DecidedAttempt>, String> {
        if crate::budget::admission_expired() || process::received_signal().is_some() {
            return Ok(None);
        }
        let SlotPlan {
            original,
            readiness,
            permit_watch,
            claim,
            released_placement,
            selection,
            reserve,
        } = plan;
        // Pool lock is held. A blocking admission attempt here would invert
        // the release order. Try both gates once, honoring release priority.
        let Some(locks) = self.try_admission_gates()? else {
            return Ok(None);
        };
        if !readiness.still_current(state_path)? {
            return Ok(None);
        }
        if original.minimum_writer_generation != Some(WRITER_GENERATION) {
            return Err("Oxide control writer generation changed during preparation".to_owned());
        }
        self.check_waiter_pool()?;
        if grant.is_some() && self.admission_reserve() != reserve {
            return Ok(None);
        }
        let waiting = self
            .slot_queue_position(original, attempt.ticket, attempt.independent_limit())?
            .or_else(|| readiness.cleaning.then_some(Wait::Clean))
            .or_else(|| readiness.capacity_wait(attempt.independent_limit()));
        if let Some(wait) = waiting {
            if matches!(wait, Wait::Clean) {
                if let Some(ticket) = attempt.ticket {
                    self.set_ticket_blocked(ticket, true)?;
                }
            }
            let published = released_placement
                .map(Self::publish_staged_state)
                .transpose()?;
            return Ok(Some(DecidedAttempt::Wait(wait, published)));
        }
        let mut choice = selection?;
        if let Some(wait) = choice.wait.take() {
            if matches!(wait, Wait::ArtifactWriter { .. }) && attempt.artifact_wait_expired() {
                return Ok(None);
            }
            if let Some(ticket) = attempt.ticket {
                self.set_ticket_blocked(ticket, true)?;
            }
            let published = released_placement
                .map(Self::publish_staged_state)
                .transpose()?;
            return Ok(Some(DecidedAttempt::Wait(wait, published)));
        }
        let PreparedClaim {
            id,
            new,
            origin,
            direct_waiter,
            staged,
        } = claim.ok_or("missing prepared Oxide record claim")?;
        if new {
            ensure_private_dir(&self.affinity_dir(id))?;
        }
        let Probe::Free(lock) = probe_lock(&self.lock_path(id), true)? else {
            return Ok(None);
        };
        if let Some(origin) = &origin {
            if !origin.stamp.still_current(&self.origin_path(id))? {
                return Ok(None);
            }
        }
        if choice.shared_from.is_some()
            && !origin
                .as_ref()
                .is_some_and(|origin| matches!(origin.built, Built::Content(_)))
        {
            return Ok(None);
        }
        let victim = if let Some((id, _)) = choice.replace.as_ref() {
            let Probe::Free(lock) = probe_lock(&self.lock_path(*id), false)? else {
                return Ok(None);
            };
            Some(lock)
        } else {
            None
        };
        let inherited_permit = if matches!(attempt.permit, Permit::Inherited) {
            let Probe::Free(marker) = probe_lock(&permit_path(&self.control, id), true)? else {
                return Err("the record's inherited permit marker is unexpectedly held".to_owned());
            };
            Some(marker)
        } else {
            None
        };
        if attempt.independent_limit().is_some() && !permit_snapshot_still_current(&permit_watch)? {
            return Ok(None);
        }
        if attempt.artifact_wait.is_some() {
            if let Some(ticket) = attempt.ticket {
                self.set_ticket_blocked(ticket, false)?;
            }
        }
        // Restamp the origin before publishing the mark that trusts it.
        let mut claimed_in = Vec::new();
        let recorded = if let Some(origin) = origin {
            claimed_in.extend(self.publish_origin(id, origin.staged)?);
            Some(origin.built)
        } else {
            None
        };
        let direct_retry = direct_waiter
            .map(|id| {
                self.take_waiter_lock(id, true)
                    .map(|lock| RetryTicket { id, lock })
            })
            .transpose()?;
        let claimed = ClaimedRecord {
            record: id,
            lock,
            recorded,
        };
        claimed_in.push(Self::publish_staged_state(staged)?);
        drop(locks);
        // The pool syncs the claim before it publishes the grant, with its own
        // lock released for the wait.
        let (outcome, eviction_note) = grant
            .expect("a claim has a prepared lease request")
            .commit_with_eviction_note(
                attempt.lease_retries,
                claimed_in
                    .into_iter()
                    .map(control_io::Published::into_directory),
            );
        Ok(Some(DecidedAttempt::Granted(GrantedAttempt {
            claimed,
            direct_retry,
            inherited_permit,
            choice,
            outcome,
            eviction_note,
            _victim: victim,
        })))
    }

    fn remove_placement_for_slot(
        state: &mut State,
        attempt: &SlotAttempt<'_>,
    ) -> Result<(), String> {
        if matches!(attempt.permit, Permit::Reserved) {
            let ticket = attempt
                .ticket
                .ok_or("the platform host permit record was lost")?;
            let index = state
                .records
                .iter()
                .position(|record| record.id == ticket && is_placement_permit(record))
                .ok_or("the platform host permit record was lost")?;
            state.records.remove(index);
        }
        Ok(())
    }

    fn finish_slot_attempt(
        &self,
        slot_attempt: &SlotAttempt<'_>,
        attempt: GrantedAttempt,
    ) -> Result<Option<Result<Lease, Wait>>, String> {
        let GrantedAttempt {
            claimed,
            mut direct_retry,
            inherited_permit,
            mut choice,
            outcome,
            eviction_note,
            _victim,
        } = attempt;
        let ticket = slot_attempt.ticket;
        if matches!(slot_attempt.permit, Permit::Reserved) {
            if let Some(ticket) = ticket {
                let _ = fs::remove_file(self.lock_path(ticket));
            }
        }
        for id in choice.forgotten.drain(..) {
            self.remove_record_files(id);
        }
        // The retirement may have committed even if the grant was refused.
        // Verify it in the durable ledger after dropping the pool lock.
        let retired = if let Some((record, slot_id)) = choice.replace.as_ref() {
            let view = snapshot(&self.pool)
                .map_err(|error| lease_error("cannot read the pool", &error))?;
            (!view.slots.iter().any(|slot| &slot.slot_id == slot_id)).then_some((*record, slot_id))
        } else {
            None
        };

        if let Some(note) = eviction_note {
            crate::summary::eprint_warning(&note);
        }
        if let Ok(Some(leased)) = &outcome {
            if let Some(note) = &leased.admission_note {
                crate::summary::eprint_warning(note);
            }
            if let Some(hold) = leased.hold.as_ref() {
                hold.set_inheritable(true)
                    .map_err(|error| format!("cannot make the slot hold inheritable: {error}"))?;
            }
        }
        let refusal = outcome
            .as_ref()
            .err()
            .map(|error| Self::slot_refusal(&choice, error));
        let lease_id = outcome
            .as_ref()
            .ok()
            .and_then(Option::as_ref)
            .map(|leased| &leased.grant.lease_id);
        let keep_place = slot_attempt.retain_place
            && outcome.as_ref().is_ok_and(|leased| {
                leased
                    .as_ref()
                    .is_some_and(|leased| leased.grant.reused_slot)
            });
        let place = ticket.or_else(|| direct_retry.as_ref().map(|retry| retry.id));
        let victim_removed = self.publish_update(
            Gate::Returning(Some(crate::budget::UNBUDGETED_LOCK_BOUND)),
            |state| {
                // The victim lock is still held. Another command may already
                // have forgotten its record after observing the retirement.
                let before = state.records.len();
                if let Some((record, _)) = retired {
                    state
                        .records
                        .retain(|entry| entry.id != record || entry.phase != Phase::Idle);
                }
                let removed = state.records.len() != before;
                let index = state
                    .records
                    .iter()
                    .position(|entry| entry.id == claimed.record)
                    .ok_or("Oxide slot record disappeared")?;
                if let Some(id) = lease_id {
                    state.records[index].lease_id = Some(id.clone());
                } else {
                    // Keep the live ticket and restore its affinity on refusal
                    // or when the pool asks us to prepare again.
                    state.settle_idle(index);
                    if let Some(checkout) = &choice.shared_from {
                        state.records[index].checkout = Some(checkout.clone());
                    }
                }
                // A queued storage retry keeps its ticket as before. A failed
                // direct attempt drops the ticket it created with the claim.
                if !keep_place && (lease_id.is_some() || direct_retry.is_some()) {
                    state.tickets.retain(|entry| Some(entry.id) != place);
                }
                Ok(removed)
            },
            |_| {
                if keep_place || matches!(refusal, Some(Ok(_))) {
                    if let Some(ticket) = ticket {
                        self.set_ticket_blocked(ticket, true)?;
                    }
                }
                Ok(None)
            },
        )?;
        if !keep_place {
            if let Some(retry) = direct_retry.take() {
                self.remove_waiter_files(retry.id)?;
            }
        }
        if let Some((record, slot_id)) = retired {
            eprintln!("oxide: evicted idle slot {slot_id} (project slot cap {PROJECT_SLOT_CAP})");
            // The slot is gone from the ledger whatever happened to its record.
            self.remove_unit_records(slot_id);
            if victim_removed {
                self.remove_record_files(record);
            }
        }
        if let Some(refusal) = refusal {
            if let Err(LeaseError::CapacityCharged { unmeasured, .. }) = &outcome {
                self.record_incomplete_walks(None, unmeasured);
            }
            return refusal.map(|wait| Some(Err(wait)));
        }
        let Ok(Some(leased)) = &outcome else {
            return Ok(None);
        };
        let grant = &leased.grant;
        let measured = &leased.measured;
        // The library's reuse walk is the only complete measurement an
        // acquiring command already made. Record it as a diagnostic bound to
        // exactly this slot generation; a failure never changes admission,
        // ownership or exit status, and no read path ever writes it.
        if let Some(measured) = measured {
            let _ = self.record_observation(Observation {
                store_id: grant.store_id.clone(),
                slot_id: measured.slot_id.clone(),
                incarnation: measured.incarnation.clone(),
                dir: measured.dir.clone(),
                measured_at_ms: process::now_ms(),
                allocated_bytes: measured.unique_allocated_bytes,
                source: ObservationSource::LeaseReuse,
                lease_id: Some(grant.lease_id.clone()),
            });
        }
        // A slot this admission could not measure completely is kept and
        // charged conservatively; record that incomplete outcome so default
        // status says `not measured (walk incomplete)` for it (oxide#186).
        self.record_incomplete_walks(Some(&grant.store_id), &leased.unmeasured);
        let Ok(Some(Leased {
            grant,
            measured,
            hold: root_hold,
            previous_workspace,
            ..
        })) = outcome
        else {
            unreachable!()
        };
        let prior = match (grant.reused_slot, claimed.recorded) {
            (false, _) => Prior::Fresh,
            (true, Some(origin)) => Prior::Known(origin),
            (true, None) => Prior::Unknown,
        };
        Ok(Some(Ok(Lease {
            slot_id: grant.slot_id,
            reused: grant.reused_slot,
            build_dir: grant.env.cargo_build_build_dir,
            store_id: grant.store_id,
            incarnation: grant.incarnation,
            scratch: None,
            prior,
            completed_graph: None,
            shared_from: choice.shared_from.take(),
            previous_workspace,
            measured,
            lease_id: grant.lease_id,
            record: claimed.record,
            retry_ticket: direct_retry,
            artifact_writer: None,
            _lock: claimed.lock,
            _inherited_permit: inherited_permit,
            yielded_permit: None,
            root_hold,
        })))
    }

    fn slot_queue_position(
        &self,
        state: &State,
        ticket: Option<u64>,
        independent_limit: Option<usize>,
    ) -> Result<Option<Wait>, String> {
        let Some(ticket) = ticket else {
            if independent_limit.is_some() {
                let mut unblocked_ahead = 0;
                for entry in &state.tickets {
                    if !self.is_ticket_blocked(entry.id)? {
                        unblocked_ahead += 1;
                    }
                }
                return Ok((unblocked_ahead > 0).then_some(Wait::Queue(unblocked_ahead + 1)));
            }
            return Ok(None);
        };
        if independent_limit.is_some() {
            return self.queue_position(state, ticket);
        }
        if !state.tickets.iter().any(|entry| entry.id == ticket) {
            return Err("Oxide wait ticket was lost".to_owned());
        }
        Ok(None)
    }

    fn queue_position(&self, state: &State, ticket: u64) -> Result<Option<Wait>, String> {
        let mut unblocked_ahead = 0;
        for entry in &state.tickets {
            if entry.id == ticket {
                return Ok((unblocked_ahead > 0).then_some(Wait::Queue(unblocked_ahead + 1)));
            }
            if !self.is_ticket_blocked(entry.id)? {
                unblocked_ahead += 1;
            }
        }
        Err("Oxide wait ticket was lost".to_owned())
    }

    /// A lock-free queue snapshot can tell us to sleep for another poll. It
    /// never authorizes a grant: eligibility is checked again with admission
    /// held. A crashed or checkout-blocked predecessor can't strand the queue.
    fn queued_behind_live_ticket(&self, ticket: u64) -> Result<Option<Wait>, String> {
        let state = self.load()?;
        let mut ahead = 0;
        for entry in &state.tickets {
            if entry.id == ticket {
                return Ok((ahead > 0).then_some(Wait::Queue(ahead + 1)));
            }
            if !self.is_ticket_blocked(entry.id)?
                && matches!(observe_lock(&self.ticket_path(entry.id))?, Probe::Held)
            {
                ahead += 1;
            }
        }
        // Let the locked path diagnose a missing or concurrently removed ticket.
        Ok(None)
    }

    /// Choose an idle slot, wait for a known checkout artifact writer, or
    /// prepare a new slot (with an idle victim when the project is at its cap).
    fn choose_slot(
        &self,
        state: &mut State,
        attempt: &SlotAttempt<'_>,
        view: &LedgerView,
    ) -> Result<SlotChoice, String> {
        let key = attempt.key;
        let awaiting = attempt.artifact_wait.map(|wait| wait.record);
        let mut forgotten = self.forget_stale_records(state, key, view);
        let mut barge_holds = BargeHolds::new(&self.pool);
        let own = self.find_own_slot(state, key, view, &mut barge_holds, awaiting)?;
        let mut existing = own.existing;
        let mut shared_from = None;
        // A project-cap replacement the library performs as part of the
        // admission below; choosing it never deletes anything itself.
        let mut replace: Option<(u64, String)> = None;
        let mut wait = None;
        let at_cap = self.project_slot_count(state, &key.identity, view) >= PROJECT_SLOT_CAP;
        let shared = if attempt.share
            && !existing.is_some_and(|index| self.record_has_slot(&state.records[index], view))
        {
            self.shared_candidate(
                state,
                key,
                view,
                at_cap,
                attempt.excluded_shared,
                &mut barge_holds,
            )?
        } else {
            None
        };
        if let Some(id) = shared {
            // This checkout's slotless record is replaced by the taken one.
            if let Some(own) = existing.map(|index| state.records[index].id) {
                state.records.retain(|record| record.id != own);
                forgotten.push(own);
            }
            let index = state
                .records
                .iter()
                .position(|record| record.id == id)
                .ok_or("the shared slot record disappeared")?;
            shared_from = state.records[index].checkout.replace(key.checkout.clone());
            existing = Some(index);
        } else if !existing.is_some_and(|index| self.record_has_slot(&state.records[index], view)) {
            if !attempt.artifact_wait_expired() {
                wait = self.checkout_artifact_wait(state, key, view, awaiting)?;
            }
            if wait.is_none() {
                match self.project_cap_replacement(state, key, view, &own, &mut barge_holds)? {
                    ProjectCap::Room => {}
                    ProjectCap::Replace(id, slot_id) => replace = Some((id, slot_id)),
                    ProjectCap::Wait(reason) => wait = Some(reason),
                }
            }
        }
        Ok(SlotChoice {
            existing,
            busy: own.busy,
            barge_held: own.barge_held_slot,
            shared_from,
            forgotten,
            replace,
            wait,
        })
    }

    fn checkout_artifact_wait(
        &self,
        state: &State,
        key: &SlotKey,
        view: &LedgerView,
        awaiting: Option<u64>,
    ) -> Result<Option<Wait>, String> {
        let (Some(artifacts), Some(graph)) = (&key.checkout_artifacts, &key.graph) else {
            return Ok(None);
        };
        let fingerprint = graph.fingerprint();
        let mut best = None;
        for record in &state.records {
            if record.checkout.as_ref() != Some(&key.checkout)
                || record.identity != key.identity
                || record.compatibility != key.compatibility
            {
                continue;
            }
            let Some(slot) = self.record_slot(record, view) else {
                continue;
            };
            let locked = || observe_lock(&self.lock_path(record.id));
            if awaiting == Some(record.id)
                && record.phase == Phase::Idle
                && slot.state == SlotOccupancy::Idle
                && super::graphs::accepts_publishing_selection(
                    &self.slot_graphs(record, &view.store_id, slot),
                    graph,
                )
            {
                // This scan already skipped that idle slot because custody
                // was still held. Poll again even if it has just been freed.
                return Ok(Some(Wait::ArtifactWriter {
                    record: record.id,
                    slot: slot.slot_id.clone(),
                }));
            }
            // The current lease must match, even when a previous build in
            // this slot used the requested graph. Cargo can invalidate shared
            // units across graphs even when their metadata hashes agree.
            if !self.writes_same_graph(record, slot, artifacts, &fingerprint)
                || !matches!(locked()?, Probe::Held)
            {
                continue;
            }
            let matching_use = self
                .slot_graphs(record, &view.store_id, slot)
                .into_iter()
                .find(|entry| entry.fingerprint == fingerprint)
                .map(|entry| entry.use_sequence);
            best = best.max(Some((
                matching_use,
                record.last_used,
                record.id,
                &slot.slot_id,
            )));
        }
        Ok(best.map(|(_, _, record, slot)| Wait::ArtifactWriter {
            record,
            slot: slot.clone(),
        }))
    }

    /// The ledger slot owned by this record's private project, if any.
    pub(super) fn record_slot<'a>(
        &self,
        record: &Record,
        view: &'a LedgerView,
    ) -> Option<&'a LedgerSlot> {
        let project = self.affinity_dir(record.id);
        view.slots.iter().find(|slot| slot.project == project)
    }

    /// Whether the ledger holds a slot for this record's private project.
    pub(super) fn record_has_slot(&self, record: &Record, view: &LedgerView) -> bool {
        self.record_slot(record, view).is_some()
    }

    /// Count slots currently owned by records of `identity` in `view`.
    fn project_slot_count(&self, state: &State, identity: &str, view: &LedgerView) -> usize {
        state
            .records
            .iter()
            .filter(|record| record.identity == identity && self.record_has_slot(record, view))
            .count()
    }

    /// Group by the repository identity used for cross-checkout reuse. A
    /// live or unverified checkout keeps all its project's orphans in their
    /// usual tier. The caller passes the same state it rechecks at claim.
    pub(super) fn throwaway_checkouts(&self, state: &State) -> BTreeMap<PathBuf, PathBuf> {
        let records = state
            .records
            .iter()
            .filter(|record| record.phase != Phase::Retired);
        let mut all_absent = BTreeMap::new();
        let mut observed = BTreeMap::new();
        for record in records.clone() {
            let project_absent = all_absent.entry(record.identity.as_str()).or_insert(true);
            *project_absent = *project_absent
                && *observed
                    .entry(record.checkout.as_deref())
                    .or_insert_with(|| checkout_is_orphaned(record.checkout.as_deref()));
        }
        records
            .filter(|record| all_absent[record.identity.as_str()])
            .filter_map(|record| Some((self.affinity_dir(record.id), record.checkout.clone()?)))
            .collect()
    }

    /// Decide what this project's slot cap allows a record that owns no slot
    /// of it. A record that is held, retired, Barge-held or uncertain (a live
    /// or unattributable lock) is never a candidate for replacement.
    fn project_cap_replacement(
        &self,
        state: &State,
        key: &SlotKey,
        view: &LedgerView,
        own: &OwnSlotProbe,
        barge_holds: &mut BargeHolds<'_>,
    ) -> Result<ProjectCap, String> {
        let project_slots = self.project_slot_count(state, &key.identity, view);
        if project_slots < PROJECT_SLOT_CAP {
            return Ok(ProjectCap::Room);
        }
        // Replace the least-recently-used eligible idle whole slot of this
        // project by ledger rank; foreign and unmeasurable slots fail the
        // library's own ownership and accounting checks.
        let mut candidates: Vec<(bool, u64, u64, u64, String)> = state
            .records
            .iter()
            .filter(|record| {
                record.phase == Phase::Idle
                    && record.identity == key.identity
                    && self.record_has_slot(record, view)
            })
            .take(oxide_storage::lease::MAX_SLOTS)
            .filter_map(|record| {
                let project = self.affinity_dir(record.id);
                view.slots
                    .iter()
                    .find(|slot| slot.project == project && slot.state == SlotOccupancy::Idle)
                    .map(|slot| {
                        (
                            !checkout_is_orphaned(record.checkout.as_deref()),
                            slot.rank,
                            slot.slot_id.parse::<u64>().unwrap_or(u64::MAX),
                            record.id,
                            slot.slot_id.clone(),
                        )
                    })
            })
            .collect();
        // A specific held compatible slot of any checkout of this repository
        // can become reusable under the existing identity and freshness
        // rules; only such a slot justifies waiting.
        let compatible_busy = state.records.iter().any(|record| {
            record.identity == key.identity
                && record.compatibility == key.compatibility
                && matches!(
                    record.phase,
                    Phase::Acquiring | Phase::Spawning | Phase::Running
                )
        });
        let chosen = own.existing.map(|index| state.records[index].id);
        let mut barge_held_victim: Option<String> = None;
        candidates.sort();
        for (_, _, _, id, slot_id) in candidates {
            if Some(id) == chosen {
                continue;
            }
            // Only an idle record whose lock and Barge hold are both free can
            // be replaced; the library rechecks its identity, ownership,
            // occupancy and complete accounting under the pool lock.
            let Probe::Free(_victim) = probe_lock(&self.lock_path(id), false)? else {
                continue;
            };
            if barge_holds.is_held(&slot_id)? {
                barge_held_victim.get_or_insert(slot_id);
                continue;
            }
            return Ok(ProjectCap::Replace(id, slot_id));
        }
        // Wait only for a specific held compatible slot of this checkout, or for
        // a Barge-held slot whose hold is kept by another process. With no such
        // slot and no safely evictable idle one, refuse honestly instead of
        // promising a deletion that a safety gate forbids.
        if own.busy || compatible_busy {
            return Ok(ProjectCap::Wait(Wait::Checkout));
        }
        if let Some(slot_id) = own.barge_held_slot.clone().or(barge_held_victim) {
            return Ok(ProjectCap::Wait(Wait::BargeHeld(slot_id)));
        }
        Err(format!(
            "the project already holds {PROJECT_SLOT_CAP} slots and none is a safely evictable idle whole slot; no compatible slot can be reused. Wait for one to become idle or free one with `oxide clean` in another checkout, then retry"
        ))
    }

    fn prepare_claim(
        &self,
        state: &mut State,
        attempt: &SlotAttempt<'_>,
        existing: Option<usize>,
        holder: &str,
        direct_waiter: Option<u64>,
    ) -> Result<PreparedClaim, String> {
        let index = if let Some(index) = existing {
            index
        } else {
            if state.records.len() >= MAX_RECORDS {
                return Err("Oxide control state reached its record limit".to_owned());
            }
            let id = state.take_id()?;
            state.records.push(Record {
                id,
                identity: attempt.key.identity.clone(),
                compatibility: attempt.key.compatibility.clone(),
                profile: attempt.profile.label().to_owned(),
                checkout: Some(attempt.key.checkout.clone()),
                phase: Phase::Idle,
                process_group: None,
                last_used: 0,
                holder: None,
                lease_id: None,
                pending_recovery: None,
                retired: None,
                lost: None,
                last_used_ms: None,
            });
            state.records.len() - 1
        };
        let previous_mark = existing.map(|index| state.records[index].last_used);
        let record = &mut state.records[index];
        record.phase = Phase::Acquiring;
        record.process_group = None;
        record.lease_id = None;
        record.holder = Some(Holder {
            pid: std::process::id(),
            started_ms: process::started_ms(),
            lease_holder: holder.to_owned(),
            command: attempt.label.map(str::to_owned),
        });
        state.touch(index)?;
        let id = state.records[index].id;
        let last_used = state.records[index].last_used;
        Self::remove_placement_for_slot(state, attempt)?;
        Ok(PreparedClaim {
            id,
            new: existing.is_none(),
            origin: previous_mark
                .map(|mark| self.prepare_origin(id, mark, last_used))
                .transpose()?
                .flatten(),
            direct_waiter,
            staged: self.stage_state(state)?,
        })
    }

    /// The library request for this record: its affinity project, the slot
    /// layout this slot joins, the pool's budget and volume reserve, and the
    /// victim a project-cap replacement may delete.
    pub(super) fn lease_request(
        &self,
        key: &SlotKey,
        profile: Profile,
        record: u64,
        holder: String,
        folders: Vec<String>,
        replace: Option<&(u64, String)>,
    ) -> Result<LeaseRequest, String> {
        let replace_slot =
            match replace {
                Some((_, slot_id)) => Some(slot_id.parse::<u64>().map_err(|_| {
                    format!("recorded replacement slot ID {slot_id:?} is not numeric")
                })?),
                None => None,
            };
        let lease_profile = match profile {
            Profile::Debug => LeaseProfile::FullDebug,
            Profile::Quick | Profile::Release => LeaseProfile::Dev,
        };
        Ok(LeaseRequest {
            pool: self.pool.clone(),
            project: self.affinity_dir(record),
            workspace: key.checkout.clone(),
            profile: lease_profile,
            holder,
            budget_bytes: self.budget,
            // The registered removable volume's free-space reserve, when this
            // pool is the removable one. It is a reserve/prune signal for an
            // unknown-size admission, never a pool-budget input.
            reserve_bytes: self.admission_reserve(),
            layout: Some(SlotLayout {
                folders,
                profile: profile.label().to_owned(),
            }),
            replace_slot,
        })
    }

    /// Wait only for a specific compatible holder. Completion of an
    /// unrelated build need not free a count or byte ceiling.
    fn slot_refusal(choice: &SlotChoice, error: &LeaseError) -> Result<Wait, String> {
        match error {
            LeaseError::BargeHeld(slot_id) => Ok(Wait::BargeHeld(slot_id.to_string())),
            LeaseError::Busy => Ok(Wait::Uncertain),
            LeaseError::Full
            | LeaseError::CapacityCharged { .. }
            | LeaseError::LedgerExhausted
            | LeaseError::SlotCeiling(_) => {
                if choice.busy {
                    let diagnosis = match error {
                        LeaseError::SlotCeiling(diagnosis) => Some(diagnosis.clone()),
                        LeaseError::CapacityCharged { .. } => Some(error.to_string()),
                        _ => None,
                    };
                    Ok(Wait::Capacity(diagnosis))
                } else if let Some(slot_id) = &choice.barge_held {
                    Ok(Wait::BargeHeld(slot_id.clone()))
                } else {
                    Err(lease_error("cannot lease a slot", error))
                }
            }
            _ => Err(lease_error("cannot lease a slot", error)),
        }
    }

    fn find_own_slot(
        &self,
        state: &State,
        key: &SlotKey,
        view: &LedgerView,
        barge_holds: &mut BargeHolds<'_>,
        awaiting: Option<u64>,
    ) -> Result<OwnSlotProbe, String> {
        let matches = |record: &Record| {
            record.phase != Phase::Retired
                && record.checkout.as_deref() == Some(key.checkout.as_path())
                && record.compatibility == key.compatibility
        };
        // Second-slot rule: this checkout may hold several records of one
        // key. Among idle records, prefer the newest success for this graph
        // or a plain build whose dependency units the test can reuse. A busy
        // slot (a live command, an interrupted one whose group may still run,
        // a lock still held, or an idle-in-ledger slot whose Barge hold is held
        // by another process) is never reused, released, evicted or relabelled
        // here. A waiter can prefer the record it was waiting for once that
        // record is idle and both locks are free.
        let mut own: Vec<_> = state
            .records
            .iter()
            .enumerate()
            .filter(|(_, record)| matches(record))
            .map(|(index, record)| (index, self.record_slot(record, view)))
            .collect();
        let mut preferred = None;
        if let Some(graph) = &key.graph {
            let fingerprint = graph.fingerprint();
            own.retain(|&(index, slot)| {
                let Some(slot) = slot else { return true };
                let record = &state.records[index];
                if record.phase != Phase::Idle {
                    return true;
                }
                let graphs = self.slot_graphs(record, &view.store_id, slot);
                if key.checkout_artifacts.is_some()
                    && !super::graphs::accepts_publishing_selection(&graphs, graph)
                {
                    return false;
                }
                for entry in graphs {
                    let exact = entry.fingerprint == fingerprint;
                    if exact || graph.can_borrow_from(&entry.graph) {
                        preferred = preferred.max(Some((entry.use_sequence, exact, index)));
                    }
                }
                true
            });
        }
        let preferred = preferred.map(|(_, _, index)| index);
        own.sort_by_key(|&(index, slot)| {
            std::cmp::Reverse((
                slot.is_some(),
                awaiting == Some(state.records[index].id),
                preferred == Some(index),
                state.records[index].last_used,
            ))
        });
        let mut existing = None;
        let mut busy = false;
        let mut barge_held_slot: Option<String> = None;
        for (index, slot) in own {
            if state.records[index].phase != Phase::Idle {
                busy = true;
                continue;
            }
            match probe_lock(&self.lock_path(state.records[index].id), false)? {
                Probe::Free(_) | Probe::Missing => {
                    if let Some(slot) = slot {
                        if barge_holds.is_held(&slot.slot_id)? {
                            barge_held_slot.get_or_insert_with(|| slot.slot_id.clone());
                            continue;
                        }
                    }
                    existing = Some(index);
                    break;
                }
                Probe::Held => busy = true,
            }
        }
        Ok(OwnSlotProbe {
            existing,
            busy,
            barge_held_slot,
        })
    }

    /// Forget idle records that no longer own a slot or match this key.
    fn forget_stale_records(
        &self,
        state: &mut State,
        key: &SlotKey,
        view: &LedgerView,
    ) -> Vec<u64> {
        let same_key = |record: &Record| {
            record.phase != Phase::Retired
                && record.checkout.as_deref() == Some(key.checkout.as_path())
                && record.compatibility == key.compatibility
        };
        let expired_tickets: Vec<u64> = state
            .records
            .iter()
            .filter(|record| {
                record.phase == Phase::Idle
                    && !self.record_has_slot(record, view)
                    && !same_key(record)
            })
            .map(|record| record.id)
            .collect();
        state
            .records
            .retain(|record| !expired_tickets.contains(&record.id));
        expired_tickets
    }

    /// Choose a folder already used by this repository, or derive a new one.
    pub(super) fn slot_folders(
        &self,
        state: &State,
        key: &SlotKey,
        view: &LedgerView,
    ) -> Vec<String> {
        // A new slot joins the folder this repository already uses, which
        // needs no Git call; otherwise its label comes from the checkout.
        let same_repository: Vec<PathBuf> = state
            .records
            .iter()
            .filter(|other| other.identity == key.identity)
            .map(|other| self.affinity_dir(other.id))
            .collect();
        let known = view
            .slots
            .iter()
            .filter(|slot| same_repository.contains(&slot.project))
            .find_map(|slot| {
                slot.dir
                    .as_deref()?
                    .split_once('/')
                    .map(|(folder, _)| folder)
            });
        match known {
            Some(folder) => vec![folder.to_owned()],
            None => identity::slot_folders(&identity::project_label(&key.checkout), &key.identity),
        }
    }

    /// An idle compatible slot of the same repository and key whose last
    /// checkout is another affinity and whose origin is trusted.
    ///
    /// Detached records (after `oxide clean`), held, Barge-held, retired,
    /// untrusted, or excluded records are never shared. Positively orphaned
    /// checkouts come first (most recently used first, preserving live
    /// checkouts' affinity). Among live checkouts, at the project cap we prefer
    /// the least-recently-used compatible slot (reusing the coldest slot
    /// instead of evicting it and rebuilding cold while preserving active
    /// checkouts' affinity); below the cap we prefer the most-recently-used
    /// slot.
    pub(super) fn shared_candidate(
        &self,
        state: &State,
        key: &SlotKey,
        view: &LedgerView,
        at_cap: bool,
        excluded_shared: &BTreeSet<u64>,
        barge_holds: &mut BargeHolds<'_>,
    ) -> Result<Option<u64>, String> {
        let mut candidates: Vec<(bool, u64, u64, &Record, &str)> = state
            .records
            .iter()
            .filter(|record| {
                record.phase == Phase::Idle
                    && record.identity == key.identity
                    && record.compatibility == key.compatibility
                    && !excluded_shared.contains(&record.id)
                    && record
                        .checkout
                        .as_ref()
                        .is_some_and(|checkout| *checkout != key.checkout)
            })
            .filter_map(|record| {
                let project = self.affinity_dir(record.id);
                view.slots
                    .iter()
                    .find(|slot| slot.project == project && slot.state == SlotOccupancy::Idle)
                    .map(|slot| {
                        let live_checkout = !checkout_is_orphaned(record.checkout.as_deref());
                        // Orphaned checkouts: warmest (highest last_used) first.
                        // Live checkouts at cap: coldest (lowest last_used) first.
                        // Live checkouts below cap: warmest (highest last_used) first.
                        let recency_key = if live_checkout && at_cap {
                            record.last_used
                        } else {
                            u64::MAX - record.last_used
                        };
                        (
                            live_checkout,
                            recency_key,
                            record.id,
                            record,
                            slot.slot_id.as_str(),
                        )
                    })
            })
            .collect();
        candidates.sort_by_key(|&(live, recency, id, _, _)| (live, recency, id));
        for (_, _, _, record, slot_id) in candidates {
            if !matches!(self.trusted_origin(record), Some(Built::Content(_))) {
                continue;
            }
            if barge_holds.is_held(slot_id)? {
                continue;
            }
            if !matches!(probe_lock(&self.lock_path(record.id), false)?, Probe::Held) {
                return Ok(Some(record.id));
            }
        }
        Ok(None)
    }

    /// The record's origin if the last command on it recorded one and no
    /// command ran since.
    pub(super) fn trusted_origin(&self, record: &Record) -> Option<Built> {
        let bytes = bounded_read(&self.origin_path(record.id), MAX_ORIGIN_BYTES).ok()??;
        Self::decode_origin(&bytes, record.last_used)
    }

    fn decode_origin(bytes: &[u8], last_used: u64) -> Option<Built> {
        let stored: OriginFile = serde_json::from_slice(bytes).ok()?;
        (stored.version == ORIGIN_VERSION && stored.mark == last_used)
            .then_some(stored.origin)
            .flatten()
    }

    fn prepare_origin(
        &self,
        id: u64,
        previous_mark: u64,
        last_used: u64,
    ) -> Result<Option<PreparedOrigin>, String> {
        let observed = control_io::read_stamped_file(&self.origin_path(id), MAX_ORIGIN_BYTES)
            .ok()
            .flatten()
            .and_then(|(bytes, stamp)| {
                Self::decode_origin(&bytes, previous_mark).map(|built| (built, stamp))
            });
        let Some((built, stamp)) = observed else {
            return Ok(None);
        };
        let staged = self.stage_origin(id, last_used, Some(&built))?;
        Ok(Some(PreparedOrigin {
            built,
            stamp,
            staged,
        }))
    }

    #[cfg(test)]
    pub(super) fn write_origin(
        &self,
        id: u64,
        mark: u64,
        origin: Option<&Built>,
    ) -> Result<(), String> {
        self.publish_origin(id, self.stage_origin(id, mark, origin)?)?
            .map_or(Ok(()), Self::sync_published)
    }

    pub(super) fn stage_origin(
        &self,
        id: u64,
        mark: u64,
        origin: Option<&Built>,
    ) -> Result<Option<control_io::StagedWrite>, String> {
        let dir = self.control.join("origins");
        ensure_private_dir(&dir)?;
        let bytes = serde_json::to_vec(&OriginFile {
            version: ORIGIN_VERSION,
            mark,
            origin,
        })
        .map_err(|error| error.to_string())?;
        if bytes.len() as u64 > MAX_ORIGIN_BYTES {
            return Ok(None);
        }
        control_io::stage_private_write(&dir, &format!("{id}.json"), &bytes)
            .map(Some)
            .map_err(|error| format!("cannot write a slot origin: {error}"))
    }

    /// Like a staged state, an origin's rename is made durable by the caller
    /// once its locks are free.
    pub(super) fn publish_origin(
        &self,
        id: u64,
        staged: Option<control_io::StagedWrite>,
    ) -> Result<Option<control_io::Published>, String> {
        if let Some(staged) = staged {
            return staged
                .publish()
                .map(Some)
                .map_err(|error| format!("cannot write a slot origin: {error}"));
        }
        // Too large to record: leave the slot untrusted.
        match fs::remove_file(self.origin_path(id)) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                Err(format!("cannot clear a slot origin: {error}"))
            }
            _ => Ok(None),
        }
    }

    #[cfg(test)]
    pub(super) fn register_ticket(&self) -> Result<(u64, File), String> {
        self.register_waiter(false)?
            .ok_or_else(|| "test ticket registration encountered churn".to_owned())
    }

    fn register_waiter(&self, already_admitted: bool) -> Result<Option<(u64, File)>, String> {
        let path = self.control.join("state.json");
        let started = Instant::now();
        loop {
            let (mut state, stamp) = self.stamped_writer_state()?;
            let dead = self.prepare_dead_waiters(&mut state)?;
            let id = Self::plan_waiter(&mut state)?;
            let staged = self.stage_state(&fenced_state(state, WRITER_GENERATION)?)?;
            #[cfg(test)]
            REGISTRATION_CHURN_TEST.with(|count| {
                if count.get() > 0 {
                    count.set(count.get() - 1);
                    let state = self.load().expect("read registration test state");
                    self.save(&state).expect("replace registration test state");
                    CHURN_BOUND_TEST.set(true);
                }
            });
            let admission = lock_admission(&self.control)?;
            if !file_still_current(stamp.as_ref(), &path)? {
                drop(admission);
                if Self::slot_retry_wait(started)? {
                    return Ok(None);
                }
                continue;
            }
            self.check_waiter_pool()?;
            let file = self.take_waiter_lock(id, already_admitted)?;
            let published = Self::publish_staged_state(staged)?;
            drop(admission);
            Self::sync_published(published)?;
            self.remove_dead_waiter_files(dead);
            return Ok(Some((id, file)));
        }
    }

    fn check_waiter_pool(&self) -> Result<(), String> {
        if self.backend == super::Backend::ApfsVolume && self.sibling.is_some() {
            let registration = crate::removable::read_registration(self.owner_control())?
                .ok_or("the selected removable pool is no longer registered")?;
            if registration.mount_point.join(registration.payload_dir()) != self.payload {
                return Err(
                    "the removable pool moved before admission; retry the command".to_owned(),
                );
            }
        }
        Ok(())
    }

    fn plan_waiter(state: &mut State) -> Result<u64, String> {
        let id = state.take_id()?;
        Self::push_waiter(state, id)?;
        Ok(id)
    }

    fn push_waiter(state: &mut State, id: u64) -> Result<(), String> {
        if state.tickets.len() >= MAX_TICKETS {
            return Err(format!(
                "the Oxide wait queue is full ({MAX_TICKETS} commands)"
            ));
        }
        state.tickets.push(Ticket {
            id,
            pid: std::process::id(),
        });
        Ok(())
    }

    /// Make a retry eligible before it gives up its active slot, or park it
    /// before any package-cache wait. FIFO checks serialize with the marker
    /// change even though it needs no control-file write.
    pub(crate) fn set_retry_blocked(
        &self,
        ticket: &RetryTicket,
        blocked: bool,
    ) -> Result<(), String> {
        if self.is_ticket_blocked(ticket.id)? != blocked {
            let _admission = lock_admission(&self.control)?;
            self.set_ticket_blocked(ticket.id, blocked)?;
        }
        Ok(())
    }

    fn take_waiter_lock(&self, id: u64, already_admitted: bool) -> Result<File, String> {
        let Probe::Free(file) = probe_lock(&self.ticket_path(id), true)? else {
            return Err("a new Oxide wait ticket is unexpectedly held".to_owned());
        };
        // A joiner may wait for storage, but it does not queue for a host permit.
        self.set_ticket_blocked(id, already_admitted)?;
        Ok(file)
    }

    /// Removing a queue entry is a release: it runs even when the admission
    /// budget has already expired, so it takes the release lock.
    pub(super) fn remove_ticket(&self, id: u64) -> Result<(), String> {
        self.update_slot_state(|state| {
            state.tickets.retain(|ticket| ticket.id != id);
            Ok(())
        })?;
        self.remove_waiter_files(id)
    }

    fn remove_waiter_files(&self, id: u64) -> Result<(), String> {
        self.set_ticket_blocked(id, false)?;
        match fs::remove_file(self.ticket_path(id)) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.to_string()),
            _ => Ok(()),
        }
    }

    /// Liveness can only disappear for an already published ticket. Keep
    /// sidecar deletion separate so the snapshot's census runs unlocked.
    pub(super) fn prepare_dead_waiters(&self, state: &mut State) -> Result<Vec<u64>, String> {
        let mut dead = Vec::new();
        let mut live = Vec::with_capacity(state.tickets.len());
        for ticket in state.tickets.drain(..) {
            if matches!(observe_lock(&self.ticket_path(ticket.id))?, Probe::Held) {
                live.push(ticket);
            } else {
                dead.push(ticket.id);
            }
        }
        state.tickets = live;
        let mut live = Vec::with_capacity(state.cleans.len());
        for clean in state.cleans.drain(..) {
            if Self::clean_mark_live(&self.ticket_path(clean.id), &clean)? {
                live.push(clean);
            } else {
                dead.push(clean.id);
            }
        }
        state.cleans = live;
        Ok(dead)
    }

    pub(super) fn remove_dead_waiter_files(&self, dead: Vec<u64>) {
        for id in dead {
            let _ = fs::remove_file(self.ticket_path(id));
            let _ = self.set_ticket_blocked(id, false);
        }
    }
}

#[cfg(test)]
mod marker_tests {
    use super::*;

    #[test]
    fn broker_rejects_a_permit_marker_that_closes_after_the_census() {
        use super::super::tests::{lease, lease_fixture};
        use std::os::unix::net::UnixStream;

        let (root, mut store, key) = lease_fixture("broker-permit-recheck");
        store.max_active = 1;
        let mut exec = lease(&store, &key, None).unwrap();
        store.yield_exec_permit(&mut exec).unwrap();
        let active = lease(&store, &key, None).unwrap();
        let Probe::Free(marker) =
            probe_lock(&permit_path(&store.control, active.record_id()), true).unwrap()
        else {
            panic!("fixture inherited marker was held");
        };
        let permits = store.exec_permits(&exec);
        let (peer, _open) = UnixStream::pair().unwrap();
        let wait = BorrowWait::for_tests(&peer);
        let mut ticket = BorrowTicket {
            store: &store,
            ticket: None,
        };
        BEFORE_PERMIT_RECHECK.set(Some(Box::new(move || drop(marker))));

        assert!(permits.try_grant(&mut ticket, &wait).unwrap().is_none());
        assert!(
            ticket.ticket.is_some(),
            "the borrower keeps its FIFO ticket"
        );
        assert!(permits.active_permit().unwrap().is_none());
        store.release(active, None).unwrap();
        assert!(permits.try_grant(&mut ticket, &wait).unwrap().is_some());
        store.release(exec, None).unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    /// A read-only probe that holds the marker for an instant must not make
    /// the owner's yield fail.
    #[test]
    fn a_marker_briefly_held_by_a_probe_is_still_taken() {
        let fixture = crate::test_fixture::TempDir::new("oxide-marker-brief").unwrap();
        let path = fixture.path().join("yielded");
        let Probe::Free(probe) = probe_lock(&path, true).unwrap() else {
            panic!("a fresh marker is free");
        };
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            drop(probe);
        });
        let taken = take_marker(&path, Duration::from_secs(2), Duration::from_millis(5));
        release.join().unwrap();
        assert!(taken.is_ok(), "{:?}", taken.err());
    }

    /// A marker that stays held past the bound is still refused.
    #[test]
    fn a_marker_held_past_the_bound_is_refused() {
        let fixture = crate::test_fixture::TempDir::new("oxide-marker-held").unwrap();
        let path = fixture.path().join("yielded");
        let Probe::Free(_holder) = probe_lock(&path, true).unwrap() else {
            panic!("a fresh marker is free");
        };
        let refused = take_marker(&path, Duration::from_millis(50), Duration::from_millis(5));
        assert_eq!(
            refused.err().as_deref(),
            Some("the exec yield marker is unexpectedly held")
        );
    }
}
