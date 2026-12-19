//! Costs observed while the Oxide pool lock is held.

use super::pool::LockedPoolFile;
use super::{
    canonical_existing_dir, current_uid, random_hex, read_private_file_bounded, MANAGED_NAME,
};
use serde::{Deserialize, Serialize};
use std::cell::{Cell, RefCell};
#[cfg(test)]
use std::fs::File;
use std::fs::OpenOptions;
use std::io::{self, Write as _};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub mod front;
pub mod holder;

const HISTORY: &str = "admission-cost.json";
const HISTORY_LOCK: &str = "admission-cost.lock";
const HISTORY_LEN: usize = 32;
const SLOW_HOLD_MICROS: u64 = 2_000_000;
const HISTORY_BYTES: u64 = 32 * 1024;
const HISTORY_LOCK_WAIT: Duration = Duration::from_millis(50);
const HISTORY_LOCK_POLL: Duration = Duration::from_millis(5);
const PHASES: [Phase; 4] = [
    Phase::Accounting,
    Phase::Adoption,
    Phase::Eviction,
    Phase::Reserve,
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Phase {
    Accounting,
    Adoption,
    Eviction,
    Reserve,
}

impl Phase {
    fn name(self) -> &'static str {
        match self {
            Self::Accounting => "accounting",
            Self::Adoption => "adoption",
            Self::Eviction => "eviction",
            Self::Reserve => "reserve",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AccountingSubPhase {
    LedgerRead,
    BargeOpen,
    BargeListing,
    BargeHold,
    EntryStat,
    InventoryListing,
    LedgerWrite,
}

#[allow(
    clippy::trivially_copy_pass_by_ref,
    reason = "Serde skip_serializing_if takes a reference"
)]
fn is_zero_u64(value: &u64) -> bool {
    *value == 0
}

#[allow(
    clippy::trivially_copy_pass_by_ref,
    reason = "Serde skip_serializing_if takes a reference"
)]
fn is_zero_usize(value: &usize) -> bool {
    *value == 0
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, Eq, PartialEq)]
#[serde(default)]
pub(crate) struct AccountingBreakdown {
    #[serde(skip_serializing_if = "is_zero_u64")]
    pub(crate) ledger_read_us: u64,
    #[serde(skip_serializing_if = "is_zero_u64")]
    pub(crate) barge_open_us: u64,
    #[serde(skip_serializing_if = "is_zero_u64")]
    pub(crate) barge_listing_us: u64,
    #[serde(skip_serializing_if = "is_zero_u64")]
    pub(crate) barge_hold_us: u64,
    #[serde(skip_serializing_if = "is_zero_u64")]
    pub(crate) entry_stat_us: u64,
    #[serde(skip_serializing_if = "is_zero_u64")]
    pub(crate) inventory_listing_us: u64,
    #[serde(skip_serializing_if = "is_zero_u64")]
    pub(crate) byte_walk_us: u64,
    #[serde(skip_serializing_if = "is_zero_u64")]
    pub(crate) walk_entries: u64,
    #[serde(skip_serializing_if = "is_zero_u64")]
    pub(crate) walk_files: u64,
    #[serde(skip_serializing_if = "is_zero_u64")]
    pub(crate) ledger_write_us: u64,
    #[serde(skip_serializing_if = "is_zero_usize")]
    pub(crate) ledger_reads: usize,
    #[serde(skip_serializing_if = "is_zero_usize")]
    pub(crate) barge_listings: usize,
    #[serde(skip_serializing_if = "is_zero_usize")]
    pub(crate) barge_holds: usize,
    #[serde(skip_serializing_if = "is_zero_usize")]
    pub(crate) entry_stats: usize,
    #[serde(skip_serializing_if = "is_zero_usize")]
    pub(crate) inventory_listings: usize,
    #[serde(skip_serializing_if = "is_zero_usize")]
    pub(crate) fallbacks: usize,
}

impl AccountingBreakdown {
    fn add_micros(&mut self, sub: AccountingSubPhase, elapsed: u64) {
        let slot = match sub {
            AccountingSubPhase::LedgerRead => &mut self.ledger_read_us,
            AccountingSubPhase::BargeOpen => &mut self.barge_open_us,
            AccountingSubPhase::BargeListing => &mut self.barge_listing_us,
            AccountingSubPhase::BargeHold => &mut self.barge_hold_us,
            AccountingSubPhase::EntryStat => &mut self.entry_stat_us,
            AccountingSubPhase::InventoryListing => &mut self.inventory_listing_us,
            AccountingSubPhase::LedgerWrite => &mut self.ledger_write_us,
        };
        *slot = slot.saturating_add(elapsed);
    }

    #[allow(
        clippy::cast_precision_loss,
        reason = "Diagnostic timings are rounded to one decimal place"
    )]
    fn format_sub_phases(&self) -> Option<String> {
        let mut parts: Vec<String> = [
            ("ledger-read", self.ledger_read_us),
            ("barge-open", self.barge_open_us),
            ("barge-listing", self.barge_listing_us),
            ("barge-hold", self.barge_hold_us),
            ("entry-stats", self.entry_stat_us),
            ("inventory-listing", self.inventory_listing_us),
            ("byte-walk", self.byte_walk_us),
            ("ledger-write", self.ledger_write_us),
        ]
        .into_iter()
        .filter(|(_, us)| *us > 0)
        .map(|(name, us)| format!("{name} {:.1} ms", us as f64 / 1000.0))
        .collect();
        if self.fallbacks > 0 {
            parts.push(format!("fallbacks {}", self.fallbacks));
        }
        (!parts.is_empty()).then(|| parts.join(", "))
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
struct Cost {
    micros: u64,
    walked: usize,
    listed: usize,
    opaque_listing: bool,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
pub(super) struct Sample {
    micros: u64,
    phases: [Cost; PHASES.len()],
    #[serde(default)]
    accounting: AccountingBreakdown,
}

impl Sample {
    fn walked(&self) -> usize {
        self.phases
            .iter()
            .fold(0_usize, |total, cost| total.saturating_add(cost.walked))
    }

    fn listed(&self) -> usize {
        self.phases
            .iter()
            .fold(0_usize, |total, cost| total.saturating_add(cost.listed))
    }

    fn opaque_listing(&self) -> bool {
        self.phases.iter().any(|cost| cost.opaque_listing)
    }

    #[allow(
        clippy::cast_precision_loss,
        reason = "Diagnostic timings are rounded to one decimal place"
    )]
    fn describe(&self) -> String {
        let mut phases = Vec::new();
        for phase in PHASES {
            let cost = self.phases[phase as usize];
            if (self.micros > SLOW_HOLD_MICROS && cost.micros != 0)
                || cost.walked != 0
                || cost.listed != 0
                || cost.opaque_listing
            {
                let sub = if phase == Phase::Accounting {
                    self.accounting
                        .format_sub_phases()
                        .map_or_default(|detail| format!(" [{detail}]"))
                } else {
                    String::new()
                };
                phases.push(format!(
                    "{} {:.1} ms{sub}, byte walks {}, inventory entries {}{}",
                    phase.name(),
                    cost.micros as f64 / 1000.0,
                    cost.walked,
                    cost.listed,
                    if cost.opaque_listing {
                        ", Barge listing count unavailable"
                    } else {
                        ""
                    }
                ));
            }
        }
        format!(
            "pool lock {:.1} ms ({})",
            self.micros as f64 / 1000.0,
            phases.join("; ")
        )
    }
}

struct Trace {
    started: Instant,
    changed: Instant,
    phase: Phase,
    sample: Sample,
}

impl Trace {
    fn switch(&mut self, phase: Phase) -> Phase {
        let now = Instant::now();
        self.sample.phases[self.phase as usize].micros = self.sample.phases[self.phase as usize]
            .micros
            .saturating_add(micros(now.duration_since(self.changed)));
        self.changed = now;
        std::mem::replace(&mut self.phase, phase)
    }
}

fn micros(duration: std::time::Duration) -> u64 {
    u64::try_from(duration.as_micros()).unwrap_or(u64::MAX)
}

thread_local! {
    static TRACE: RefCell<Option<Trace>> = const { RefCell::new(None) };
    static SUMMARY: Cell<Option<[Option<Sample>; PHASES.len() * 2]>> = const { Cell::new(None) };
}

/// Collect notable holds for this CLI command, including preparation and retries.
pub fn start_summary() {
    SUMMARY.set(Some([None; PHASES.len() * 2]));
}

/// Consume this command's notable holds. Each phase keeps its strongest sample.
#[must_use]
pub fn take_summary() -> Option<String> {
    let samples = SUMMARY.take()?;
    let descriptions: Vec<_> = samples
        .into_iter()
        .flatten()
        .map(|sample| sample.describe())
        .collect();
    (!descriptions.is_empty()).then(|| descriptions.join(" / "))
}

pub(super) struct PoolLock {
    file: Option<LockedPoolFile>,
    control: Option<PathBuf>,
    front: Option<front::Span>,
    _defer_front_writes: front::DeferWrites,
    /// When the lock was given up for a disk sync.
    paused: Option<Instant>,
}

impl PoolLock {
    /// Release the lock for a disk sync. The hold's sample stays open, and
    /// [`Self::resume`] leaves the time in between out of it.
    pub(super) fn pause(mut self) -> Self {
        if self.control.is_some() {
            TRACE.with_borrow_mut(|trace| {
                if let Some(trace) = trace {
                    trace.switch(trace.phase);
                }
            });
        }
        drop(self.file.take());
        drop(self.front.take());
        self.paused = Some(Instant::now());
        self
    }

    pub(super) fn resume(&mut self, file: LockedPoolFile) {
        self.file = Some(file);
        self.front = Some(front::span(front::Phase::PoolSection));
        self.leave_out_pause();
    }

    fn leave_out_pause(&mut self) {
        let Some(paused) = self.paused.take() else {
            return;
        };
        if self.control.is_none() {
            return;
        }
        let now = Instant::now();
        TRACE.with_borrow_mut(|trace| {
            if let Some(trace) = trace {
                trace.started += now.duration_since(paused);
                trace.changed = now;
            }
        });
    }

    pub(super) fn new(file: LockedPoolFile, pool: &Path, phase: Option<Phase>) -> Self {
        let started = Instant::now();
        let control = phase.map(|phase| {
            TRACE.set(Some(Trace {
                started,
                changed: started,
                phase,
                sample: Sample::default(),
            }));
            pool.join(MANAGED_NAME)
        });
        front::count(|sample| sample.pool_sections += 1);
        Self {
            file: Some(file),
            control,
            front: Some(front::span(front::Phase::PoolSection)),
            _defer_front_writes: front::defer_writes(),
            paused: None,
        }
    }
}

impl Drop for PoolLock {
    fn drop(&mut self) {
        drop(self.file.take());
        drop(self.front.take());
        self.leave_out_pause();
        let Some(control) = self.control.as_deref() else {
            return;
        };
        let Some(mut trace) = TRACE.take() else {
            return;
        };
        trace.switch(trace.phase);
        trace.sample.micros = micros(trace.started.elapsed());
        let sample = trace.sample;
        if sample.micros > SLOW_HOLD_MICROS || sample.walked() > 1 || sample.opaque_listing() {
            let phase = PHASES
                .into_iter()
                .max_by_key(|phase| {
                    let cost = sample.phases[*phase as usize];
                    if sample.micros > SLOW_HOLD_MICROS {
                        (cost.micros, 0, cost.opaque_listing)
                    } else {
                        (0, cost.walked, cost.opaque_listing)
                    }
                })
                .unwrap_or(trace.phase);
            if let Some(mut summary) = SUMMARY.get() {
                let current =
                    &mut summary[phase as usize * 2 + usize::from(sample.opaque_listing())];
                let weight = |s: &Sample| {
                    (
                        s.micros > SLOW_HOLD_MICROS,
                        s.walked(),
                        s.opaque_listing(),
                        s.micros,
                    )
                };
                if current
                    .as_ref()
                    .is_none_or(|old| weight(&sample) > weight(old))
                {
                    *current = Some(sample);
                }
                SUMMARY.set(Some(summary));
            }
        }
        if let Err(error) = record(control, sample) {
            eprintln!(
                "oxide: admission cost could not be recorded ({error}): {}",
                sample.describe()
            );
        }
    }
}

pub(crate) fn in_phase<T>(phase: Phase, action: impl FnOnce() -> T) -> T {
    struct Restore(Phase);
    impl Drop for Restore {
        fn drop(&mut self) {
            TRACE.with_borrow_mut(|trace| {
                if let Some(trace) = trace {
                    trace.switch(self.0);
                }
            });
        }
    }
    let _restore =
        TRACE.with_borrow_mut(|trace| trace.as_mut().map(|trace| Restore(trace.switch(phase))));
    // Eviction and reserve pruning are Barge deletion work in the command's
    // own timing too.
    let _timing = matches!(phase, Phase::Eviction | Phase::Reserve)
        .then(|| crate::timing::span(crate::timing::Phase::Trash));
    action()
}

pub(crate) fn in_accounting_sub_phase<T>(sub: AccountingSubPhase, action: impl FnOnce() -> T) -> T {
    let started = TRACE.with_borrow(|trace| trace.is_some().then(Instant::now));
    let result = action();
    if let Some(started) = started {
        let elapsed = micros(started.elapsed());
        TRACE.with_borrow_mut(|trace| {
            if let Some(trace) = trace {
                trace.sample.accounting.add_micros(sub, elapsed);
            }
        });
    }
    result
}

fn observe_accounting(action: impl FnOnce(&mut AccountingBreakdown)) {
    TRACE.with_borrow_mut(|trace| {
        if let Some(trace) = trace {
            action(&mut trace.sample.accounting);
        }
    });
}

pub(crate) fn counted_ledger_read() {
    observe_accounting(|detail| detail.ledger_reads = detail.ledger_reads.saturating_add(1));
}

pub(crate) fn counted_barge_listing() {
    front::count(|sample| sample.inventories += 1);
    observe_accounting(|detail| detail.barge_listings = detail.barge_listings.saturating_add(1));
}

pub(crate) fn counted_barge_hold() {
    observe_accounting(|detail| detail.barge_holds = detail.barge_holds.saturating_add(1));
}

pub(crate) fn counted_entry_stat(count: usize) {
    front::count(|sample| sample.entry_probes += count);
    observe_accounting(|detail| detail.entry_stats = detail.entry_stats.saturating_add(count));
}

pub(crate) fn counted_inventory_listing() {
    front::count(|sample| sample.inventories += 1);
    observe_accounting(|detail| {
        detail.inventory_listings = detail.inventory_listings.saturating_add(1);
    });
}

pub(crate) fn counted_fallback() {
    observe_accounting(|detail| {
        detail.fallbacks = detail.fallbacks.saturating_add(1);
    });
}

fn observe(action: impl FnOnce(&mut Cost)) {
    TRACE.with_borrow_mut(|trace| {
        if let Some(trace) = trace {
            action(&mut trace.sample.phases[trace.phase as usize]);
        }
    });
}

pub(crate) fn walked(roots: usize) {
    front::count(|sample| sample.walks += roots);
    observe(|cost| cost.walked = cost.walked.saturating_add(roots));
}

pub(crate) fn counted_walk_entries(entries: u64, files: u64) {
    observe_accounting(|cost| {
        cost.walk_entries = cost.walk_entries.saturating_add(entries);
        cost.walk_files = cost.walk_files.saturating_add(files);
    });
}

pub(crate) fn listed(roots: usize) {
    observe(|cost| cost.listed = cost.listed.saturating_add(roots));
}

pub(crate) fn opaque_listing() {
    front::count(|sample| sample.inventories += 1);
    observe(|cost| cost.opaque_listing = true);
}

fn read(control: &Path) -> Result<Vec<Sample>, String> {
    read_history(control, HISTORY)
}

fn read_history<T: serde::de::DeserializeOwned>(
    control: &Path,
    history: &str,
) -> Result<Vec<T>, String> {
    parse(&read_bytes(control, history)?)
}

/// The history file's bytes, empty when there is none. A file that is not this
/// user's private regular file refuses.
fn read_bytes(control: &Path, history: &str) -> Result<Vec<u8>, String> {
    let path = control.join(history);
    match std::fs::symlink_metadata(&path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(b"[]".to_vec()),
        Err(error) => return Err(error.to_string()),
        Ok(_) => {}
    }
    read_private_file_bounded(&path, HISTORY_BYTES).map_err(|error| error.to_string())
}

fn parse<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Result<Vec<T>, String> {
    let history: Vec<T> = serde_json::from_slice(bytes).map_err(|error| error.to_string())?;
    if history.len() > HISTORY_LEN {
        return Err("admission history exceeds its sample limit".into());
    }
    Ok(history)
}

/// Replace the history atomically without flushing it to disk.
///
/// Every observed pool open records a sample, usually while the command holds
/// admission. A durable replacement costs two full disk flushes (about 100 ms
/// each on a USB volume, far more under build load), which every other command
/// then waited out for a figure only `oxide status` reads (oxide#390). A crash
/// may leave the file empty or partial; the next sample starts it again.
fn replace(control: &Path, history: &str, bytes: &[u8]) -> Result<(), String> {
    let temp = control.join(format!(
        "{history}.tmp-{}",
        random_hex(8).map_err(|error| error.to_string())?
    ));
    let result = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temp)
        .and_then(|mut file| file.write_all(bytes))
        .and_then(|()| std::fs::rename(&temp, control.join(history)));
    result.map_err(|error| {
        let _ = std::fs::remove_file(&temp);
        error.to_string()
    })
}

#[allow(
    clippy::large_types_passed_by_value,
    reason = "The history writer takes ownership of the sample"
)]
fn record(control: &Path, sample: Sample) -> Result<(), String> {
    record_history(control, HISTORY, sample)
}

#[allow(unsafe_code, reason = "Calls libc flock")]
fn record_history<T: Serialize + serde::de::DeserializeOwned>(
    control: &Path,
    name: &str,
    sample: T,
) -> Result<(), String> {
    // An open that refused before creating control state has no safe place
    // for a receipt. Do not create a control directory on that path.
    canonical_existing_dir(control, true).map_err(|error| error.to_string())?;
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(control.join(HISTORY_LOCK))
        .map_err(|error| error.to_string())?;
    let metadata = lock.metadata().map_err(|error| error.to_string())?;
    if !metadata.is_file() || metadata.uid() != current_uid() || metadata.mode() & 0o077 != 0 {
        return Err("admission cost lock is not private".into());
    }
    // Recording is best-effort and can run from Drop. A stuck history
    // writer must not hold up the command indefinitely.
    let deadline = Instant::now() + HISTORY_LOCK_WAIT;
    loop {
        // SAFETY: the open descriptor stays live until the write ends.
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            break;
        }
        let error = io::Error::last_os_error();
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(error.to_string());
        }
        match error.kind() {
            io::ErrorKind::Interrupted => {}
            io::ErrorKind::WouldBlock => {
                #[cfg(test)]
                if let Some(release) = history_tests::RELEASE_ON_CONTENTION.take() {
                    release();
                }
                std::thread::sleep(remaining.min(HISTORY_LOCK_POLL));
            }
            _ => return Err(error.to_string()),
        }
    }
    let mut history = parse::<T>(&read_bytes(control, name)?).unwrap_or_default();
    if history.len() == HISTORY_LEN {
        history.remove(0);
    }
    history.push(sample);
    let bytes = serde_json::to_vec(&history).map_err(|error| error.to_string())?;
    if bytes.len() as u64 > HISTORY_BYTES {
        return Err("admission history exceeds its byte limit".into());
    }
    replace(control, name, &bytes)
}

/// Describe recent maxima using recorded data only.
#[allow(
    clippy::cast_precision_loss,
    reason = "Diagnostic timings are rounded to one decimal place"
)]
pub fn recorded(pool: &Path) -> Result<Option<String>, String> {
    let history = read(&pool.join(MANAGED_NAME))?;
    let Some(slowest) = history.iter().max_by_key(|sample| sample.micros) else {
        return Ok(None);
    };
    let walked = history.iter().map(Sample::walked).max().unwrap_or(0);
    let listed = history.iter().map(Sample::listed).max().unwrap_or(0);
    let opaque = history
        .iter()
        .filter(|sample| sample.opaque_listing())
        .count();
    let slow_phase = PHASES
        .into_iter()
        .max_by_key(|phase| slowest.phases[*phase as usize].micros)
        .unwrap_or(Phase::Accounting);
    let phase_label = if slow_phase == Phase::Accounting {
        match slowest.accounting.format_sub_phases() {
            Some(detail) => format!("{}: {detail}", slow_phase.name()),
            None => slow_phase.name().to_owned(),
        }
    } else {
        slow_phase.name().to_owned()
    };
    Ok(Some(format!(
        "recent admission maxima ({} holds): lock {:.1} ms ({phase_label}), byte walks {walked}, explicit inventory entries {listed}{}",
        history.len(),
        slowest.micros as f64 / 1000.0,
        if opaque == 0 { String::new() } else { format!(", Barge listing count unavailable for {opaque} holds") }
    )))
}

#[cfg(test)]
pub(super) fn latest(pool: &Path) -> (u64, usize, usize, bool) {
    let history = read(&pool.join(MANAGED_NAME)).unwrap();
    let sample = history.last().unwrap();
    (
        sample.micros,
        sample.walked(),
        sample.listed(),
        sample.opaque_listing(),
    )
}

#[cfg(test)]
pub(super) fn latest_breakdown(pool: &Path) -> AccountingBreakdown {
    let history = read(&pool.join(MANAGED_NAME)).unwrap();
    history.last().unwrap().accounting
}

#[cfg(test)]
pub(super) fn recent_walk_counts(pool: &Path, limit: usize) -> Vec<(usize, u64, u64)> {
    read(&pool.join(MANAGED_NAME))
        .unwrap()
        .iter()
        .rev()
        .take(limit)
        .map(|sample| {
            (
                sample.walked(),
                sample.accounting.walk_entries,
                sample.accounting.walk_files,
            )
        })
        .collect()
}

#[cfg(test)]
mod history_tests {
    use super::*;
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    use std::sync::{mpsc, Arc, Mutex};

    thread_local! {
        pub(super) static RELEASE_ON_CONTENTION: Cell<Option<Box<dyn FnOnce()>>> =
            const { Cell::new(None) };
    }

    fn record_while_locked(control: &Path, release_on_contention: bool) -> Result<(), String> {
        let holder = File::open(control.join(HISTORY_LOCK)).unwrap();
        assert!(crate::lock_retry::exclusive(&holder).unwrap());
        let holder = Arc::new(Mutex::new(Some(holder)));
        let retry_holder = Arc::clone(&holder);
        let result = std::thread::scope(|scope| {
            let (send, receive) = mpsc::channel();
            scope.spawn(move || {
                if release_on_contention {
                    // Release only after the first failed flock attempt.
                    RELEASE_ON_CONTENTION.set(Some(Box::new(move || {
                        drop(retry_holder.lock().unwrap().take());
                    })));
                }
                let _ = send.send(record_history(control, HISTORY, 2_u64));
            });
            let result = receive.recv_timeout(Duration::from_secs(5));
            // If recording regresses to a blocking flock, release the holder
            // before the scope joins so the test fails without hanging.
            drop(holder.lock().unwrap().take());
            result
        });
        result.expect("history recording blocked behind the held lock")
    }

    fn history_fixture(label: &str) -> (crate::test_fixture::TempDir, PathBuf) {
        let fixture = crate::test_fixture::TempDir::new(label).unwrap();
        let control = fixture.path().canonicalize().unwrap();
        std::fs::set_permissions(&control, std::fs::Permissions::from_mode(0o700)).unwrap();
        record_history(&control, HISTORY, 1_u64).unwrap();
        (fixture, control)
    }

    #[test]
    fn a_contended_history_lock_times_out_without_replacing_history() {
        let (_fixture, control) = history_fixture("history-held");
        let path = control.join(HISTORY);
        let before = std::fs::read(&path).unwrap();
        let error = record_while_locked(&control, false).unwrap_err();
        assert_eq!(
            error,
            io::Error::from_raw_os_error(libc::EWOULDBLOCK).to_string()
        );
        assert_eq!(std::fs::read(path).unwrap(), before);
    }

    #[test]
    fn history_recording_retries_after_a_contended_lock_is_released() {
        let (_fixture, control) = history_fixture("history-retry");
        record_while_locked(&control, true).unwrap();
        assert_eq!(read_history::<u64>(&control, HISTORY).unwrap(), [1, 2]);
    }

    /// The history is replaced without a disk flush, so a crash may leave it
    /// empty or partial. The next sample starts it again, privately, instead
    /// of failing for ever.
    #[test]
    fn a_partial_history_is_started_again_and_a_shared_one_still_refuses() {
        let control = crate::test_fixture::temp_dir().join(format!(
            "oxide-admission-history-{}-{}",
            std::process::id(),
            random_hex(8).unwrap()
        ));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&control)
            .unwrap();
        let control = std::fs::canonicalize(control).unwrap();
        let path = control.join(HISTORY);
        for partial in ["", "[{\"micros\":"] {
            std::fs::write(&path, partial).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
            record(&control, Sample::default()).unwrap();
            assert_eq!(read(&control).unwrap().len(), 1);
        }
        record(&control, Sample::default()).unwrap();
        assert_eq!(read(&control).unwrap().len(), 2);
        let metadata = std::fs::metadata(&path).unwrap();
        assert_eq!(metadata.mode() & 0o777, 0o600);
        let mut names: Vec<_> = std::fs::read_dir(&control)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names, ["admission-cost.json", "admission-cost.lock"]);

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        record(&control, Sample::default()).unwrap_err();
        std::fs::remove_dir_all(&control).unwrap();
    }
}
