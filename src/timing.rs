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

use std::cell::RefCell;
use std::fmt::Write as _;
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
    Freshness => "freshness",
    Seeding => "seeding",
    SeedLock => "seed_lock",
    ChildSetup => "child_setup",
    Spawn => "spawn",
    Child => "child",
    GroupClosure => "group_closure",
    Program => "program",
    SeedPublish => "seed_publish",
    Prune => "prune",
    Trash => "trash",
    Flush => "flush",
    Release => "release",
    Closeout => "closeout",
    Other => "other",
}

const COUNT: usize = PHASES.len();

/// The lock-wait phases also report how many waits there were and the longest.
const LOCKS: [Phase; 3] = [Phase::AdmissionLock, Phase::PoolLock, Phase::SeedLock];

struct Frame {
    phase: Phase,
    own: Duration,
}

struct Recorder {
    started: Instant,
    /// Time already spent when recording started.
    startup: Duration,
    /// The last instant time was attributed up to.
    changed: Instant,
    open: Vec<Frame>,
    totals: [Duration; COUNT],
    spans: [u64; COUNT],
    longest: [Duration; COUNT],
    attempts: u64,
    blocked: u64,
    blocked_time: Duration,
}

impl Recorder {
    fn new(startup: Duration, now: Instant) -> Self {
        let mut totals = [Duration::ZERO; COUNT];
        totals[Phase::Startup as usize] = startup;
        Self {
            started: now,
            startup,
            changed: now,
            open: Vec::new(),
            totals,
            spans: [0; COUNT],
            longest: [Duration::ZERO; COUNT],
            attempts: 0,
            blocked: 0,
            blocked_time: Duration::ZERO,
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

    /// Open a span and return the depth that closes it. A lock wait inside
    /// seeding or seed publication is reported as a seeding lock wait.
    fn push(&mut self, mut phase: Phase, now: Instant) -> usize {
        self.settle(now);
        let seeding = |frame: &Frame| matches!(frame.phase, Phase::Seeding | Phase::SeedPublish);
        if LOCKS.contains(&phase) && self.open.iter().any(seeding) {
            phase = Phase::SeedLock;
        }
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
            "oxide: timing {{\"v\":1,\"pid\":{},\"wall_ms\":{},\"phases_ms\":{{",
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
        line.push_str("}}");
        line
    }
}

thread_local! {
    static RECORDER: RefCell<Option<Recorder>> = const { RefCell::new(None) };
}

fn with<R>(action: impl FnOnce(&mut Recorder) -> R) -> Option<R> {
    RECORDER.with(|cell| cell.borrow_mut().as_mut().map(action))
}

/// Start recording this thread's command. The time since the process was
/// created counts as `startup` where the kernel reports it (macOS).
pub fn start() {
    let startup = since_process_creation();
    RECORDER.with(|cell| *cell.borrow_mut() = Some(Recorder::new(startup, Instant::now())));
}

/// Stop recording and return the report line, once. `None` when nothing was
/// recording.
pub fn take_line() -> Option<String> {
    let recorder = RECORDER.with(|cell| cell.borrow_mut().take())?;
    Some(recorder.finish(Instant::now()))
}

/// An open phase. Dropping it returns to the enclosing phase.
#[must_use = "a phase ends when its span is dropped"]
pub struct Span {
    depth: Option<usize>,
}

impl Span {
    /// Report this span's own time under another phase, decided after it
    /// opened.
    pub fn rename(&self, phase: Phase) {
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
        if let Some(depth) = self.depth {
            with(|recorder| recorder.close(depth, Instant::now()));
        }
    }
}

/// Enter `phase` until the returned span is dropped.
pub fn span(phase: Phase) -> Span {
    Span {
        depth: with(|recorder| recorder.push(phase, Instant::now())),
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
fn since_process_creation() -> Duration {
    // SAFETY: an all-zero `proc_bsdinfo` is a valid value of plain integers.
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: `info` is writable for exactly `size` bytes.
    let written = unsafe {
        libc::proc_pidinfo(
            libc::getpid(),
            libc::PROC_PIDTBSDINFO,
            0,
            (&mut info as *mut libc::proc_bsdinfo).cast(),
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
        let mut recorder = Recorder::new(Duration::from_millis(7), base);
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
    fn a_renamed_span_and_a_seeding_lock_report_under_their_own_phases() {
        let base = Instant::now();
        let mut recorder = Recorder::new(Duration::ZERO, base);
        let attempt = recorder.push(Phase::Lease, base);
        recorder.open[attempt].phase = Phase::AdmissionPoll;
        recorder.close(attempt, at(base, 4));
        let seeding = recorder.push(Phase::Seeding, at(base, 4));
        recorder.push(Phase::PoolLock, at(base, 6));
        // Closing the outer span also closes the lock wait inside it.
        recorder.close(seeding, at(base, 9));
        let value = report(&recorder.finish(at(base, 9)));
        assert_eq!(value["phases_ms"]["admission_poll"], 4.0);
        assert_eq!(value["phases_ms"]["lease"], 0.0);
        assert_eq!(value["phases_ms"]["seeding"], 2.0);
        assert_eq!(value["phases_ms"]["seed_lock"], 3.0);
        assert_eq!(value["phases_ms"]["pool_lock"], 0.0);
    }

    #[test]
    fn nothing_is_recorded_unless_started_and_the_line_is_taken_once() {
        assert!(take_line().is_none());
        drop(span(Phase::Lease));
        attempt(true, Duration::from_secs(1));
        assert!(take_line().is_none());
        start();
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
}
