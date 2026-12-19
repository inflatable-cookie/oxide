//! Opt-in per-phase wall timing for one command (oxide#390).
//!
//! The phases partition the whole wall time. Time belongs to the innermost
//! open [`Span`] on the recording thread, and to `other` when none is open, so
//! the figures add up to the wall time without double counting. Spans opened on
//! any other thread, or while nothing is recording, do nothing: work beside the
//! command's own path (the trash settle worker, output readers) is not wall
//! time of the command, only the command's wait for it is.
//!
//! The phase definitions are in the workflow contract
//! (`docs/knowledge/contracts/workflow.md`, "Phase timing").
//!
//! Each record also names the build that produced it: this package's version
//! and the source pin its compiled-in stamp carries (oxide#523). The pin is
//! supplied by the binary, which owns reading the stamp; a build without one
//! reports `null`. Nothing here reads a receipt or the filesystem.

use std::cell::RefCell;
use std::fmt::Write as _;
use std::fs::File;
use std::os::unix::fs::MetadataExt;
use std::time::{Duration, Instant};

macro_rules! phases {
    ($($variant:ident => $name:literal,)+) => {
        /// One part of a command's wall time, in report order.
        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
        pub enum Phase {
            $($variant,)+
        }

        const PHASES: &[(Phase, &str)] = &[$((Phase::$variant, $name),)+];
    };
}

phases! {
    Startup => "startup",
    FrontDoor => "front_door",
    Session => "session",
    Handoff => "handoff",
    Placement => "placement",
    StoreOpen => "store_open",
    RemovableDeclare => "removable_declare",
    Workspace => "workspace",
    Outputs => "outputs",
    Queue => "queue",
    HostLimit => "host_limit",
    OtherWait => "other_wait",
    PermitBorrow => "permit_borrow",
    AdmissionLock => "admission_lock",
    PoolLock => "pool_lock",
    PoolOpen => "pool_open",
    AdmissionPoll => "admission_poll",
    Lease => "lease",
    SlotSizing => "slot_sizing",
    Freshness => "freshness",
    ChildSetup => "child_setup",
    Spawn => "spawn",
    Child => "child",
    GroupClosure => "group_closure",
    Program => "program",
    Prune => "prune",
    Trash => "trash",
    Flush => "flush",
    Release => "release",
    ReleaseLedger => "release_ledger",
    ReleaseControl => "release_control",
    Closeout => "closeout",
    Other => "other",
}

const COUNT: usize = PHASES.len();

/// The lock-wait phases also report how many waits there were and the longest.
const LOCKS: [Phase; 2] = [Phase::AdmissionLock, Phase::PoolLock];

struct Frame {
    phase: Phase,
    own: Duration,
}

/// This package's version, the figure `oxide --version` prints.
const BUILD_VERSION: &str = env!("CARGO_PKG_VERSION");

/// A JSON string for a value the binary validates before it gets here (the
/// version and a 40-hex pin), so the record cannot be broken by its content.
fn json_string(text: &str) -> String {
    serde_json::Value::String(text.to_owned()).to_string()
}

struct Recorder {
    started: Instant,
    /// Time already spent when recording started.
    startup: Duration,
    /// The source pin this build's compiled-in stamp names, if it carries one.
    source_pin: Option<&'static str>,
    /// The last instant time was attributed up to.
    changed: Instant,
    open: Vec<Frame>,
    totals: [Duration; COUNT],
    spans: [u64; COUNT],
    longest: [Duration; COUNT],
    attempts: u64,
    blocked: u64,
    blocked_time: Duration,
    admission_holds: Holds,
    lock_trace: Option<LockTrace>,
    admission_clock: Option<AdmissionClock>,
    admission: Option<AdmissionTiming>,
}

#[derive(Clone, Copy, Debug, Default)]
struct Waits {
    queue: Duration,
    other: Duration,
    locks: Duration,
}

struct AdmissionClock {
    started: Instant,
    baseline: Waits,
    holds: Holds,
}

struct AdmissionTiming {
    elapsed: Duration,
    waited: Waits,
    holds: Holds,
}

#[derive(Clone, Copy, Debug, Default)]
struct Holds {
    count: u64,
    total: Duration,
    longest: Duration,
}

impl Holds {
    fn record(&mut self, hold: Duration) {
        self.count += 1;
        self.total += hold;
        self.longest = self.longest.max(hold);
    }
}

// A bounded opt-in trace aligns processes on the same monotonic clock.
const LOCK_TRACE_LIMIT: usize = 4096;

struct LockTrace {
    origin_ns: u128,
    entries: Vec<[u128; 5]>,
}

impl LockTrace {
    #[allow(unsafe_code, reason = "Calls libc clock_gettime")]
    fn new() -> Option<Self> {
        let mut time = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: time is writable and CLOCK_MONOTONIC is supported on Unix.
        if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &raw mut time) } != 0 {
            return None;
        }
        Some(Self {
            origin_ns: Duration::new(time.tv_sec.try_into().ok()?, time.tv_nsec.try_into().ok()?)
                .as_nanos(),
            entries: Vec::new(),
        })
    }
}

impl Recorder {
    fn new(startup: Duration, now: Instant, source_pin: Option<&'static str>) -> Self {
        let mut totals = [Duration::ZERO; COUNT];
        totals[Phase::Startup as usize] = startup;
        Self {
            started: now,
            startup,
            source_pin,
            changed: now,
            open: Vec::new(),
            totals,
            spans: [0; COUNT],
            longest: [Duration::ZERO; COUNT],
            attempts: 0,
            blocked: 0,
            blocked_time: Duration::ZERO,
            admission_holds: Holds::default(),
            lock_trace: None,
            admission_clock: None,
            admission: None,
        }
    }

    /// Attribute the time since the last change to the innermost open span.
    fn settle(&mut self, now: Instant) {
        let elapsed = now.saturating_duration_since(self.changed);
        self.changed = now;
        match self.open.last_mut() {
            Some(frame) => frame.own += elapsed,
            None => self.totals[Phase::Other as usize] += elapsed,
        }
    }

    fn waits(&mut self, now: Instant) -> Waits {
        self.settle(now);
        let sum = |phases: &[Phase]| {
            let closed: Duration = phases
                .iter()
                .map(|phase| self.totals[*phase as usize])
                .sum();
            let open: Duration = self
                .open
                .iter()
                .filter(|frame| phases.contains(&frame.phase))
                .map(|frame| frame.own)
                .sum();
            closed + open
        };
        Waits {
            queue: sum(&[Phase::Queue, Phase::HostLimit]),
            other: sum(&[Phase::OtherWait, Phase::PermitBorrow]),
            locks: sum(&LOCKS),
        }
    }

    fn start_admission(&mut self, now: Instant) {
        self.admission = None;
        self.admission_clock = Some(AdmissionClock {
            started: now,
            baseline: self.waits(now),
            holds: Holds::default(),
        });
    }

    fn finish_admission(&mut self, now: Instant) {
        let Some(clock) = self.admission_clock.take() else {
            return;
        };
        let waited = self.waits(now);
        self.admission = Some(AdmissionTiming {
            elapsed: now.saturating_duration_since(clock.started),
            waited: Waits {
                queue: waited.queue.saturating_sub(clock.baseline.queue),
                other: waited.other.saturating_sub(clock.baseline.other),
                locks: waited.locks.saturating_sub(clock.baseline.locks),
            },
            holds: clock.holds,
        });
    }

    /// Open a span and return the depth that closes it.
    fn push(&mut self, phase: Phase, now: Instant) -> usize {
        self.settle(now);
        self.open.push(Frame {
            phase,
            own: Duration::ZERO,
        });
        self.open.len() - 1
    }

    /// Close the span at `depth`, with any span still open inside it.
    fn close(&mut self, depth: usize, now: Instant) {
        self.settle(now);
        while self.open.len() > depth {
            let Some(frame) = self.open.pop() else { break };
            let index = frame.phase as usize;
            self.totals[index] += frame.own;
            self.spans[index] += 1;
            self.longest[index] = self.longest[index].max(frame.own);
        }
    }

    /// The one report line. Open spans are closed at `now`.
    fn finish(mut self, now: Instant) -> String {
        self.close(0, now);
        let wall = self.startup + now.saturating_duration_since(self.started);
        let ms = |duration: Duration| format!("{:.3}", duration.as_secs_f64() * 1000.0);
        let mut line = format!(
            "oxide: timing {{\"v\":1,\"build\":{{\"version\":{},\"source_pin\":{}}},\"pid\":{},\"wall_ms\":{},\"phases_ms\":{{",
            json_string(BUILD_VERSION),
            self.source_pin.map_or_else(|| "null".to_owned(), json_string),
            std::process::id(),
            ms(wall)
        );
        for (index, (phase, name)) in PHASES.iter().enumerate() {
            let separator = if index == 0 { "" } else { "," };
            let _ = write!(
                line,
                "{separator}\"{name}\":{}",
                ms(self.totals[*phase as usize])
            );
        }
        let _ = write!(
            line,
            "}},\"attempts\":{{\"total\":{},\"blocked\":{},\"blocked_ms\":{}}},\"lock_waits\":{{",
            self.attempts,
            self.blocked,
            ms(self.blocked_time)
        );
        for (index, phase) in LOCKS.iter().enumerate() {
            let separator = if index == 0 { "" } else { "," };
            let _ = write!(
                line,
                "{separator}\"{}\":{{\"count\":{},\"longest_ms\":{}}}",
                PHASES[*phase as usize].1,
                self.spans[*phase as usize],
                ms(self.longest[*phase as usize])
            );
        }
        line.push('}');
        self.admission_holds
            .write_json(&mut line, "admission_lock_holds");
        if let Some(admission) = self.admission {
            let Waits {
                queue,
                other,
                locks,
            } = admission.waited;
            let work = admission.elapsed.saturating_sub(queue + other + locks);
            let _ = write!(line,
                ",\"admission\":{{\"elapsed_ns\":{},\"queue_ns\":{},\"other_wait_ns\":{},\"lock_wait_ns\":{},\"work_ns\":{}",
                admission.elapsed.as_nanos(), queue.as_nanos(), other.as_nanos(), locks.as_nanos(),
                work.as_nanos());
            admission.holds.write_json(&mut line, "lock_holds");
            line.push('}');
        }
        if let Some(trace) = self.lock_trace {
            let _ = write!(
                line,
                ",\"admission_lock_trace\":{{\"dropped\":{},\"intervals\":[",
                self.admission_holds
                    .count
                    .saturating_sub(trace.entries.len() as u64)
            );
            for (index, [device, inode, waiting, acquired, released]) in
                trace.entries.into_iter().enumerate()
            {
                let separator = if index == 0 { "" } else { "," };
                let _ = write!(
                    line,
                    "{separator}[{device},{inode},{waiting},{acquired},{released}]"
                );
            }
            line.push_str("]}");
        }
        line.push('}');
        line
    }
}

impl Holds {
    fn write_json(self, line: &mut String, name: &str) {
        let _ = write!(
            line,
            ",\"{name}\":{{\"count\":{},\"total_ms\":{:.3},\"longest_ms\":{:.3}}}",
            self.count,
            self.total.as_secs_f64() * 1000.0,
            self.longest.as_secs_f64() * 1000.0,
        );
    }
}

thread_local! {
    static RECORDER: RefCell<Option<Recorder>> = const { RefCell::new(None) };
    /// The open phases and lock holds on this thread, kept whether or not
    /// timing records, so a lock holder can be named (oxide#502).
    static OPEN: RefCell<OpenStack> = const { RefCell::new(OpenStack::new()) };
}

fn with<R>(action: impl FnOnce(&mut Recorder) -> R) -> Option<R> {
    RECORDER.with(|cell| cell.borrow_mut().as_mut().map(action))
}

/// Start recording this thread's command. The time since the process was
/// created counts as `startup` where the kernel reports it (macOS).
/// `source_pin` is the pin the build's compiled-in stamp names; `None` records
/// `null`.
pub fn start(source_pin: Option<&'static str>) {
    let startup = since_process_creation();
    RECORDER.with(|cell| {
        *cell.borrow_mut() = Some(Recorder::new(startup, Instant::now(), source_pin));
    });
}

/// Start the pre-child measurement at the same instant as the admission budget.
pub fn admission_started(now: Instant) {
    with(|recorder| recorder.start_admission(now));
}

/// Freeze the pre-child measurement before any execution or release work.
pub fn admission_finished(now: Instant) {
    with(|recorder| recorder.finish_admission(now));
}

/// Also record individual wait and hold intervals for cross-process comparison.
pub fn start_lock_trace(source_pin: Option<&'static str>) {
    let startup = since_process_creation();
    let mut recorder = Recorder::new(startup, Instant::now(), source_pin);
    recorder.lock_trace = LockTrace::new();
    RECORDER.with(|cell| *cell.borrow_mut() = Some(recorder));
}

/// Own an admission flock and record its lifetime, including work in nested
/// timing phases. The descriptor is closed before the hold is recorded.
#[derive(Debug)]
pub struct AdmissionLock {
    /// Released first in `drop`, so recording a long hold never extends it.
    file: Option<File>,
    /// When the lock was taken, not when the wait for it began.
    acquired: Instant,
    /// Where a long hold is named. Absent for a lock taken without a control
    /// directory.
    control: Option<std::path::PathBuf>,
    /// Names the phase that held most of this hold; see [`begin_hold`].
    hold: u64,
    sample: Option<LockSample>,
    cost: Option<crate::lease::admission_cost::front::Hold>,
}

#[derive(Debug)]
struct LockSample {
    waiting: Instant,
    acquired: Instant,
    identity: Option<(u64, u64)>,
}

impl AdmissionLock {
    #[must_use]
    pub fn acquired_for(file: File, waiting: Instant, control: &std::path::Path) -> Self {
        let cost = crate::lease::admission_cost::front::Hold::start(control);
        let mut lock = Self::acquired(file, waiting);
        lock.cost = cost;
        lock.control = Some(control.to_owned());
        lock
    }

    #[must_use]
    pub fn acquired(file: File, waiting: Instant) -> Self {
        let acquired = Instant::now();
        let sample = with(|recorder| {
            let identity = recorder.lock_trace.as_ref().and_then(|_| {
                let metadata = file.metadata().ok()?;
                Some((metadata.dev(), metadata.ino()))
            });
            LockSample {
                waiting,
                acquired,
                identity,
            }
        });
        Self {
            file: Some(file),
            acquired,
            control: None,
            hold: begin_hold(),
            sample,
            cost: None,
        }
    }
}

impl Drop for AdmissionLock {
    fn drop(&mut self) {
        // Every timer stops at the unlock instant. Naming a long hold writes
        // history under its own lock, which must not lengthen this hold.
        self.file.take();
        let released = Instant::now();
        let held = released.saturating_duration_since(self.acquired);
        let ended = end_hold(self.hold);
        self.sample.take();
        self.cost.take();
        if held < crate::lease::admission_cost::holder::SLOW_HOLD {
            return;
        }
        if let Some(control) = self.control.take() {
            if let Err(error) = crate::lease::admission_cost::holder::record(&control, held, &ended)
            {
                eprintln!("oxide: admission lock holder could not be recorded ({error})");
            }
        }
    }
}

impl Drop for LockSample {
    fn drop(&mut self) {
        let released = Instant::now();
        with(|recorder| {
            let held = released.saturating_duration_since(self.acquired);
            recorder.admission_holds.record(held);
            if let Some(clock) = &mut recorder.admission_clock {
                clock.holds.record(held);
            }
            if let (Some(trace), Some((device, inode))) = (&mut recorder.lock_trace, self.identity)
            {
                if trace.entries.len() < LOCK_TRACE_LIMIT {
                    let ns = |at: Instant| {
                        trace.origin_ns + at.saturating_duration_since(recorder.started).as_nanos()
                    };
                    trace.entries.push([
                        device.into(),
                        inode.into(),
                        ns(self.waiting),
                        ns(self.acquired),
                        ns(released),
                    ]);
                }
            }
        });
    }
}

/// Stop recording and return the report line, once. `None` when nothing was
/// recording.
#[must_use]
pub fn take_line() -> Option<String> {
    let recorder = RECORDER.with(|cell| cell.borrow_mut().take())?;
    Some(recorder.finish(Instant::now()))
}

/// An open phase. Dropping it returns to the enclosing phase.
#[must_use = "a phase ends when its span is dropped"]
pub struct Span {
    depth: Option<usize>,
    /// This span's entry in the open-phase stack.
    open: usize,
}

impl Span {
    /// Report this span's own time under another phase, decided after it
    /// opened.
    pub fn rename(&self, phase: Phase) {
        let now = Instant::now();
        OPEN.with(|stack| stack.borrow_mut().rename(self.open, phase, now));
        if let Some(depth) = self.depth {
            with(|recorder| {
                if let Some(frame) = recorder.open.get_mut(depth) {
                    frame.phase = phase;
                }
            });
        }
    }
}

impl Drop for Span {
    fn drop(&mut self) {
        let now = Instant::now();
        if let Some(depth) = self.depth {
            with(|recorder| recorder.close(depth, now));
        }
        OPEN.with(|stack| stack.borrow_mut().close(self.open, now));
    }
}

/// Enter `phase` until the returned span is dropped.
pub fn span(phase: Phase) -> Span {
    let now = Instant::now();
    let open = OPEN.with(|stack| stack.borrow_mut().push(phase, now));
    Span {
        depth: with(|recorder| recorder.push(phase, now)),
        open,
    }
}

/// Start a lock hold on this thread. [`end_hold`] names the phase that held
/// most of it.
pub(crate) fn begin_hold() -> u64 {
    let now = Instant::now();
    OPEN.with(|stack| stack.borrow_mut().begin_hold(now))
}

/// Offer one finished disk operation or lock wait to every hold open on this
/// thread. Each hold keeps its slowest one (oxide#538).
pub(crate) fn held_operation(operation: &'static str, file: &'static str, took: Duration) {
    OPEN.with(|stack| {
        stack.borrow_mut().operation(HeldOperation {
            operation,
            file,
            took,
        });
    });
}

/// One timed operation made while a lock was held. Both names are fixed text.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct HeldOperation {
    pub(crate) operation: &'static str,
    pub(crate) file: &'static str,
    pub(crate) took: Duration,
}

/// What a finished hold spent its time on.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct HoldEnd {
    pub(crate) phase: &'static str,
    pub(crate) slowest: Option<HeldOperation>,
}

/// End a hold begun on this thread and return the phase that held most of it,
/// with the slowest operation made during it.
/// Time counts for every phase that was innermost while the hold was open,
/// including an enclosing phase that started before the hold, and for a phase
/// that closed before the end. Lock waits never name a hold. `"none"` when no
/// non-wait phase ran during the hold. A hold ended on another thread is not
/// known here and reports `"none"`.
pub(crate) fn end_hold(id: u64) -> HoldEnd {
    let now = Instant::now();
    OPEN.with(|stack| stack.borrow_mut().end_hold(id, now))
}

const NO_PHASE: &str = "none";

/// The always-on phase stack. It attributes each slice of time to the innermost
/// open phase, and to every open hold's totals for that phase. A hold is named
/// by the non-wait phase with the largest total, so enclosing phases that run
/// through the hold count as well as phases opened inside it.
struct OpenStack {
    frames: Vec<Phase>,
    /// When the innermost phase last changed; `None` before the first phase.
    changed: Option<Instant>,
    holds: Vec<HoldTrace>,
    next_hold: u64,
}

struct HoldTrace {
    id: u64,
    /// Innermost time per phase while this hold was open.
    totals: [Duration; COUNT],
    slowest: Option<HeldOperation>,
}

impl OpenStack {
    const fn new() -> Self {
        Self {
            frames: Vec::new(),
            changed: None,
            holds: Vec::new(),
            next_hold: 0,
        }
    }

    /// Attribute the time since the last change to the innermost phase, in
    /// the stack's own record and in each open hold.
    fn settle(&mut self, now: Instant) {
        if let (Some(&phase), Some(changed)) = (self.frames.last(), self.changed) {
            let elapsed = now.saturating_duration_since(changed);
            for hold in &mut self.holds {
                hold.totals[phase as usize] += elapsed;
            }
        }
        self.changed = Some(now);
    }

    fn push(&mut self, phase: Phase, now: Instant) -> usize {
        self.settle(now);
        self.frames.push(phase);
        self.frames.len() - 1
    }

    /// Close the frame at `index` and any opened inside it.
    fn close(&mut self, index: usize, now: Instant) {
        self.settle(now);
        self.frames.truncate(index);
    }

    fn rename(&mut self, index: usize, phase: Phase, now: Instant) {
        self.settle(now);
        if let Some(slot) = self.frames.get_mut(index) {
            *slot = phase;
        }
    }

    fn begin_hold(&mut self, now: Instant) -> u64 {
        self.settle(now);
        self.next_hold += 1;
        self.holds.push(HoldTrace {
            id: self.next_hold,
            totals: [Duration::ZERO; COUNT],
            slowest: None,
        });
        self.next_hold
    }

    fn operation(&mut self, operation: HeldOperation) {
        for hold in &mut self.holds {
            if hold
                .slowest
                .is_none_or(|slowest| operation.took > slowest.took)
            {
                hold.slowest = Some(operation);
            }
        }
    }

    fn end_hold(&mut self, id: u64, now: Instant) -> HoldEnd {
        self.settle(now);
        let Some(position) = self.holds.iter().position(|hold| hold.id == id) else {
            return HoldEnd {
                phase: NO_PHASE,
                slowest: None,
            };
        };
        let hold = self.holds.remove(position);
        let longest = PHASES
            .iter()
            .map(|(phase, _)| *phase)
            .filter(|phase| !LOCKS.contains(phase) && hold.totals[*phase as usize] > Duration::ZERO)
            .max_by_key(|phase| hold.totals[*phase as usize]);
        HoldEnd {
            phase: longest.map_or(NO_PHASE, |phase| PHASES[phase as usize].1),
            slowest: hold.slowest,
        }
    }
}

/// Run `action` as `phase`.
pub fn timed<T>(phase: Phase, action: impl FnOnce() -> T) -> T {
    let _span = span(phase);
    action()
}

/// Count one admission attempt. A blocked one also adds its whole length,
/// including the lock waits and pool opens reported under their own phases.
pub fn attempt(blocked: bool, elapsed: Duration) {
    with(|recorder| {
        recorder.attempts += 1;
        if blocked {
            recorder.blocked += 1;
            recorder.blocked_time += elapsed;
        }
    });
}

/// Wall time between this process's creation and now; zero when unknown.
#[cfg(target_os = "macos")]
#[allow(unsafe_code, reason = "Uses libc getpid, proc_pidinfo")]
fn since_process_creation() -> Duration {
    // SAFETY: an all-zero `proc_bsdinfo` is a valid value of plain integers.
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let Ok(size) = libc::c_int::try_from(std::mem::size_of::<libc::proc_bsdinfo>()) else {
        return Duration::ZERO;
    };
    // SAFETY: `info` is writable for exactly `size` bytes.
    let written = unsafe {
        libc::proc_pidinfo(
            libc::getpid(),
            libc::PROC_PIDTBSDINFO,
            0,
            (&raw mut info).cast(),
            size,
        )
    };
    if written != size {
        return Duration::ZERO;
    }
    let created =
        Duration::from_secs(info.pbi_start_tvsec) + Duration::from_micros(info.pbi_start_tvusec);
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH + created)
        .unwrap_or(Duration::ZERO)
}

#[cfg(not(target_os = "macos"))]
fn since_process_creation() -> Duration {
    Duration::ZERO
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(base: Instant, ms: u64) -> Instant {
        base + Duration::from_millis(ms)
    }

    fn report(line: &str) -> serde_json::Value {
        serde_json::from_str(line.strip_prefix("oxide: timing ").unwrap()).unwrap()
    }

    #[test]
    fn nested_phases_partition_the_whole_wall_time() {
        let base = Instant::now();
        let mut recorder = Recorder::new(Duration::from_millis(7), base, None);
        // 0..10 other, 10..20 lease, 20..50 admission lock, 50..55 lease,
        // 55..90 other.
        let lease = recorder.push(Phase::Lease, at(base, 10));
        let lock = recorder.push(Phase::AdmissionLock, at(base, 20));
        recorder.close(lock, at(base, 50));
        recorder.close(lease, at(base, 55));
        let value = report(&recorder.finish(at(base, 90)));
        let phases = value["phases_ms"].as_object().unwrap();
        assert_eq!(phases.len(), COUNT);
        assert_eq!(phases["startup"], 7.0);
        assert_eq!(phases["lease"], 15.0);
        assert_eq!(phases["admission_lock"], 30.0);
        assert_eq!(phases["other"], 45.0);
        let sum: f64 = phases.values().map(|value| value.as_f64().unwrap()).sum();
        assert_eq!(value["wall_ms"], 97.0);
        assert!((sum - 97.0).abs() < 1e-6, "{sum}");
        assert_eq!(value["lock_waits"]["admission_lock"]["count"], 1);
        assert_eq!(value["lock_waits"]["admission_lock"]["longest_ms"], 30.0);
    }

    #[test]
    fn the_record_names_the_build_and_its_source_pin_or_null() {
        let base = Instant::now();
        let pin = "0123456789abcdef0123456789abcdef01234567";
        // An installer-stamped build names its version and pin, and the record
        // stays at v1 because the field is additive.
        let stamped = report(&Recorder::new(Duration::ZERO, base, Some(pin)).finish(base));
        assert_eq!(stamped["v"], 1);
        assert_eq!(stamped["build"]["version"], BUILD_VERSION);
        assert_eq!(stamped["build"]["source_pin"], pin);
        // An unstamped build says so instead of guessing at a checkout.
        let unstamped = report(&Recorder::new(Duration::ZERO, base, None).finish(base));
        assert_eq!(unstamped["build"]["version"], BUILD_VERSION);
        assert_eq!(unstamped["build"]["source_pin"], serde_json::Value::Null);
    }

    #[test]
    fn a_renamed_span_and_a_nested_lock_report_under_their_own_phases() {
        let base = Instant::now();
        let mut recorder = Recorder::new(Duration::ZERO, base, None);
        let attempt = recorder.push(Phase::Lease, base);
        recorder.open[attempt].phase = Phase::AdmissionPoll;
        recorder.close(attempt, at(base, 4));
        let release = recorder.push(Phase::Release, at(base, 4));
        recorder.push(Phase::PoolLock, at(base, 6));
        // Closing the outer span also closes the lock wait inside it.
        recorder.close(release, at(base, 9));
        let value = report(&recorder.finish(at(base, 9)));
        assert_eq!(value["phases_ms"]["admission_poll"], 4.0);
        assert_eq!(value["phases_ms"]["lease"], 0.0);
        assert_eq!(value["phases_ms"]["release"], 2.0);
        assert_eq!(value["phases_ms"]["pool_lock"], 3.0);
    }

    #[test]
    fn nothing_is_recorded_unless_started_and_the_line_is_taken_once() {
        assert!(take_line().is_none());
        drop(span(Phase::Lease));
        attempt(true, Duration::from_secs(1));
        assert!(take_line().is_none());
        start(None);
        let outer = span(Phase::Release);
        std::thread::scope(|scope| {
            // Another thread's spans are not this command's wall time.
            scope.spawn(|| drop(span(Phase::Trash)));
        });
        outer.rename(Phase::Flush);
        drop(outer);
        attempt(false, Duration::from_millis(1));
        attempt(true, Duration::from_millis(2));
        let value = report(&take_line().unwrap());
        assert_eq!(value["phases_ms"]["trash"], 0.0);
        assert_eq!(value["phases_ms"]["release"], 0.0);
        assert_eq!(value["attempts"]["total"], 2);
        assert_eq!(value["attempts"]["blocked"], 1);
        assert_eq!(value["attempts"]["blocked_ms"], 2.0);
        assert!(take_line().is_none());
    }

    #[test]
    fn phase_order_matches_its_discriminant() {
        for (index, (phase, _)) in PHASES.iter().enumerate() {
            assert_eq!(*phase as usize, index);
        }
    }

    #[test]
    fn admission_counts_only_waits_and_holds_between_budget_and_child_start() {
        let base = Instant::now();
        let mut recorder = Recorder::new(Duration::ZERO, base, None);
        let front_door = recorder.push(Phase::FrontDoor, base);
        let lock = recorder.push(Phase::AdmissionLock, at(base, 2));
        recorder.close(lock, at(base, 4));
        recorder.start_admission(at(base, 10));
        let queue = recorder.push(Phase::Queue, at(base, 11));
        recorder.close(queue, at(base, 15));
        let lock = recorder.push(Phase::AdmissionLock, at(base, 16));
        recorder.close(lock, at(base, 19));
        recorder
            .admission_clock
            .as_mut()
            .unwrap()
            .holds
            .record(Duration::from_millis(1));
        recorder.finish_admission(at(base, 21));
        recorder.close(front_door, at(base, 22));
        let release = recorder.push(Phase::AdmissionLock, at(base, 30));
        recorder.close(release, at(base, 40));

        let value = report(&recorder.finish(at(base, 45)));
        assert_eq!(value["phases_ms"]["admission_lock"], 15.0);
        assert_eq!(value["admission"]["elapsed_ns"], 11_000_000);
        assert_eq!(value["admission"]["queue_ns"], 4_000_000);
        assert_eq!(value["admission"]["lock_wait_ns"], 3_000_000);
        assert_eq!(value["admission"]["work_ns"], 4_000_000);
        assert_eq!(value["admission"]["lock_holds"]["longest_ms"], 1.0);
    }

    #[test]
    fn a_hold_is_timed_from_acquisition_not_from_the_wait_for_it() {
        // The wait began five seconds before the lock was taken; only the time
        // it was held is hold time.
        let waiting = Instant::now().checked_sub(Duration::from_secs(5)).unwrap();
        start(None);
        let lock = AdmissionLock::acquired(File::open("/dev/null").unwrap(), waiting);
        std::thread::sleep(Duration::from_millis(20));
        drop(lock);
        let value = report(&take_line().unwrap());
        let holds = &value["admission_lock_holds"];
        assert_eq!(holds["count"], 1);
        let longest = holds["longest_ms"].as_f64().unwrap();
        assert!((20.0..1_000.0).contains(&longest), "{longest}");
    }

    #[test]
    fn a_hold_is_named_by_the_phase_that_held_most_of_it_after_that_phase_closed() {
        let hold = begin_hold();
        {
            let outer = span(Phase::Lease);
            {
                let _open = span(Phase::PoolOpen);
                std::thread::sleep(Duration::from_millis(30));
            }
            {
                // A lock wait inside the hold never names it.
                let _wait = span(Phase::PoolLock);
                std::thread::sleep(Duration::from_millis(60));
            }
            drop(outer);
        }
        assert_eq!(end_hold(hold).phase, "pool_open");
    }

    #[test]
    fn an_enclosing_phase_that_runs_through_the_hold_names_it() {
        // The shape of a production hold: the lease phase is open around the
        // whole hold, and the slow part runs without any nested timing span.
        let outer = span(Phase::Lease);
        let hold = begin_hold();
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(end_hold(hold).phase, "lease");
        drop(outer);
    }

    #[test]
    fn a_brief_nested_phase_does_not_name_a_hold_its_enclosing_phase_held() {
        let outer = span(Phase::Lease);
        let hold = begin_hold();
        std::thread::sleep(Duration::from_millis(60));
        {
            let _brief = span(Phase::Flush);
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(end_hold(hold).phase, "lease");
        drop(outer);
    }

    #[test]
    fn time_before_the_hold_is_not_counted_for_it() {
        let outer = span(Phase::Prune);
        std::thread::sleep(Duration::from_millis(40));
        let hold = begin_hold();
        {
            let _flush = span(Phase::Flush);
            std::thread::sleep(Duration::from_millis(5));
        }
        // Prune held the 40 ms before the hold, which does not count.
        assert_eq!(end_hold(hold).phase, "flush");
        drop(outer);
    }

    #[test]
    fn a_hold_with_no_phase_during_it_is_named_none() {
        let hold = begin_hold();
        assert_eq!(end_hold(hold).phase, "none");
    }

    #[test]
    fn a_slow_history_write_does_not_lengthen_a_long_hold() {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let fixture = crate::test_fixture::TempDir::new("long-hold-contended").unwrap();
        let pool = fixture.path().canonicalize().unwrap();
        let control = pool.join(crate::lease::MANAGED_NAME);
        std::fs::create_dir(&control).unwrap();
        std::fs::set_permissions(&control, std::fs::Permissions::from_mode(0o700)).unwrap();
        // Another holder of the history lock makes naming this hold wait out
        // its bound before the record is refused.
        let contender = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(control.join("admission-cost.lock"))
            .unwrap();
        assert!(crate::lock_retry::exclusive(&contender).unwrap());

        start(None);
        let lock =
            AdmissionLock::acquired_for(File::open("/dev/null").unwrap(), Instant::now(), &control);
        let slept = {
            let begun = Instant::now();
            std::thread::sleep(
                crate::lease::admission_cost::holder::SLOW_HOLD + Duration::from_millis(50),
            );
            begun.elapsed()
        };
        drop(lock);
        drop(contender);
        let value = report(&take_line().unwrap());
        let longest = value["admission_lock_holds"]["longest_ms"]
            .as_f64()
            .unwrap();
        let slept_ms = slept.as_secs_f64() * 1000.0;
        assert!(
            longest < slept_ms + 25.0,
            "held {longest} ms, slept {slept_ms} ms"
        );
    }

    #[test]
    fn a_hold_of_the_slow_threshold_names_the_slow_phase_when_it_is_released() {
        use crate::lease::admission_cost::holder;
        use std::os::unix::fs::PermissionsExt;
        let fixture = crate::test_fixture::TempDir::new("long-hold-released").unwrap();
        let pool = fixture.path().canonicalize().unwrap();
        let control = pool.join(crate::lease::MANAGED_NAME);
        std::fs::create_dir(&control).unwrap();
        std::fs::set_permissions(&control, std::fs::Permissions::from_mode(0o700)).unwrap();

        let lock =
            AdmissionLock::acquired_for(File::open("/dev/null").unwrap(), Instant::now(), &control);
        let _phase = span(Phase::Prune);
        std::thread::sleep(holder::SLOW_HOLD + Duration::from_millis(50));
        drop(lock);

        let line = holder::recorded(&pool).unwrap().unwrap();
        assert!(
            line.contains(&format!("by pid {}", std::process::id())),
            "{line}"
        );
        assert!(line.ends_with("at phase prune)"), "{line}");
    }

    #[test]
    fn long_hold_distinguishes_removable_declare_release_ledger_and_release_control() {
        for (outer, inner, expected) in [
            (
                Phase::StoreOpen,
                Phase::RemovableDeclare,
                "removable_declare",
            ),
            (Phase::Release, Phase::ReleaseLedger, "release_ledger"),
            (Phase::Release, Phase::ReleaseControl, "release_control"),
        ] {
            let _outer = span(outer);
            let hold = begin_hold();
            {
                let _inner = span(inner);
                std::thread::sleep(Duration::from_millis(20));
            }
            assert_eq!(end_hold(hold).phase, expected);
        }
    }
}
