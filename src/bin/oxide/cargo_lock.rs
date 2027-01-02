//! Diagnostics for Cargo's package-cache and checkout artifact-directory locks.
//!
//! Cargo takes `<CARGO_HOME>/.package-cache` with `flock` for its registry
//! work, so one long `cargo update` can stall every Cargo sharing the home.
//! Oxide cannot bound another Cargo's lock. It can name the lock and the
//! processes that have it open, time its own wait, and refuse to fall back to
//! a slot that waits behind the same lock. Openers come from `lsof` and `ps`,
//! and the holder among them from the lock state of its descriptor: a process
//! they cannot name is reported as unknown, never guessed.
//!
//! Owning contract: `docs/knowledge/contracts/workflow.md` (Cargo home).

use crate::cache_wait::{CacheWait, Expiry};
use crate::store::{flock_nonblocking, flock_shared_nonblocking};
use crate::{cargo_home, cli, graph, layout};
use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Cargo's lock file under a Cargo home.
const LOCK_FILE: &str = ".package-cache";
/// How often a watch looks at the lock while a command runs.
const INTERVAL: Duration = Duration::from_secs(1);
/// How often an unchanged wait is repeated with its elapsed time.
const HEARTBEAT: Duration = Duration::from_secs(30);
/// The least time between two lines when only the processes changed, so a
/// long wait in a moving queue does not print a line per turn.
const CHANGE_GAP: Duration = Duration::from_secs(5);
/// How often the pre-lease check polls `exclusively_held` for release.
const PRE_LEASE_POLL: Duration = Duration::from_millis(200);
/// Command text shown for a holder, cut to keep one line readable.
const SHOWN_COMMAND: usize = 100;
/// Short recovery guidance shared across pre-lease waits, in-slot watches,
/// timeout reports and `oxide status`.
const RECOVERY_HINT: &str = "to recover: stop your own stuck holder (never delete/edit .package-cache); avoid online cargo update/fetch while sharing (use --offline); last resort: task-local CARGO_HOME (re-downloads registry)";

/// The lock file under a Cargo home.
pub(crate) fn package_cache(home: &Path) -> PathBuf {
    home.join(LOCK_FILE)
}

/// The Cargo home a command runs with: its explicit `CARGO_HOME` (a Barge
/// shared cache sets one), or the inherited one. `None` when neither is known.
pub(crate) fn home_of(command: &Command) -> Option<PathBuf> {
    match command.get_envs().find(|(key, _)| *key == "CARGO_HOME") {
        Some((_, Some(value))) => Some(PathBuf::from(value)),
        Some((_, None)) => None,
        None => cargo_home::resolve().ok(),
    }
}

/// Whether another open file holds the lock exclusively. The probe takes a
/// shared lock for an instant: that conflicts only with an exclusive holder,
/// so a shared holder does not count here. Waiter detection does not use
/// this: Cargo acquires exclusively, so a shared holder stalls it too (see
/// `waiting_on_lock`). It never creates the file, and it drops its
/// descriptor before returning.
pub(crate) fn exclusively_held(lock: &Path) -> bool {
    let Ok(file) = std::fs::File::open(lock) else {
        return false;
    };
    matches!(flock_shared_nonblocking(&file), Ok(false))
}

/// Whether any holder, shared or exclusive, currently contends the lock.
/// The gate takes an exclusive lock without blocking on a separate
/// descriptor: that attempt fails for either holding mode, so it covers
/// the shared case too, and it succeeds (briefly holding the lock, for
/// one descriptor's lifetime) only when the lock is free. Waiter
/// detection calls `lsof` only past this gate, so a free lock costs no
/// process spawn. It never creates the file.
pub(crate) fn lock_contended(lock: &Path) -> bool {
    let Ok(file) = std::fs::File::open(lock) else {
        return false;
    };
    matches!(flock_nonblocking(&file), Ok(false))
}

/// A process with the lock file open.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Opener {
    pid: i32,
    group: i32,
    elapsed: String,
    command: String,
    /// `lsof` reports a write lock.
    exclusive: bool,
    /// The process holds the lock, in either mode, rather than waiting for it.
    holds: bool,
}

/// The processes with the lock file open, excluding Oxide itself. `None`
/// when `lsof` cannot be run.
fn openers(lock: &Path) -> Option<Vec<Opener>> {
    let listed = Command::new("lsof")
        .args(["-nP", "-w", "-Fpl"])
        .arg(lock)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    // `lsof` exits 1 when nothing has the file open, which is an empty list.
    let own = i32::try_from(std::process::id()).ok();
    let mut locks = parse_lsof(&String::from_utf8_lossy(&listed.stdout));
    if let Some(own) = own {
        locks.remove(&own);
    }
    let pids: Vec<_> = locks.keys().map(ToString::to_string).collect();
    if pids.is_empty() {
        return Some(Vec::new());
    }
    let described = Command::new("ps")
        .args(["-o", "pid=,pgid=,etime=,command=", "-p"])
        .arg(pids.join(","))
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let file = std::fs::metadata(lock).ok();
    let mut openers: Vec<_> = String::from_utf8_lossy(&described.stdout)
        .lines()
        .filter_map(parse_ps_line)
        .map(|mut opener| {
            opener.exclusive = locks.get(&opener.pid).copied().unwrap_or(false);
            opener.holds = opener.exclusive
                || file
                    .as_ref()
                    .is_some_and(|file| descriptor_was_locked(opener.pid, file));
            opener
        })
        .collect();
    // Name the holder first; the sort is stable for the rest.
    openers.sort_by_key(|opener| !opener.holds);
    Some(openers)
}

/// The processes among `openers` that hold the lock.
fn holding(openers: &[Opener]) -> BTreeSet<i32> {
    openers
        .iter()
        .filter(|opener| opener.holds)
        .map(|opener| opener.pid)
        .collect()
}

/// Whether `pid` has a descriptor on `file` that was granted a `flock`.
///
/// Darwin's `lsof` cannot tell a holder from a waiter, but the kernel marks
/// the open file when a lock is granted, and not while it waits. The mark
/// outlasts an unlock until the file is closed; Cargo closes it at once. The
/// flag is not in the public headers, so any doubt answers `false`: the holder
/// is then unidentified, which never counts as progress.
#[cfg(target_os = "macos")]
#[allow(unsafe_code, reason = "Uses libc proc_pidinfo, proc_pidfdinfo")]
fn descriptor_was_locked(pid: i32, file: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;

    /// XNU's `FWASLOCKED`.
    const WAS_LOCKED: u32 = 0x4000;
    /// `PROC_PIDFDVNODEINFO` from `<sys/proc_info.h>`, absent from `libc`.
    const VNODE_INFO: libc::c_int = 1;
    /// Descriptors read per process, far above what a Cargo has open.
    const MAX_FDS: usize = 4096;

    /// `struct vnode_fdinfo` from `<sys/proc_info.h>`.
    #[repr(C)]
    struct VnodeFdInfo {
        open_flags: u32,
        status: u32,
        offset: libc::off_t,
        kind: i32,
        guard_flags: u32,
        vnode: libc::vnode_info,
    }

    let entry = std::mem::size_of::<libc::proc_fdinfo>();
    let mut fds = vec![
        libc::proc_fdinfo {
            proc_fd: 0,
            proc_fdtype: 0
        };
        MAX_FDS
    ];
    let (Ok(capacity), Ok(size)) = (
        libc::c_int::try_from(entry * MAX_FDS),
        libc::c_int::try_from(std::mem::size_of::<VnodeFdInfo>()),
    ) else {
        return false;
    };
    // SAFETY: `fds` is writable for exactly `capacity` bytes.
    let written = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDLISTFDS,
            0,
            fds.as_mut_ptr().cast(),
            capacity,
        )
    };
    let count = usize::try_from(written).unwrap_or(0) / entry;
    fds.iter().take(count).any(|fd| {
        if i64::from(fd.proc_fdtype) != i64::from(libc::PROX_FDTYPE_VNODE) {
            return false;
        }
        // SAFETY: an all-zero value of these plain integers is valid.
        let mut info: VnodeFdInfo = unsafe { std::mem::zeroed() };
        // SAFETY: `info` is writable for exactly `size` bytes.
        let written = unsafe {
            libc::proc_pidfdinfo(pid, fd.proc_fd, VNODE_INFO, (&raw mut info).cast(), size)
        };
        let stat = &info.vnode.vi_stat;
        written == size
            && info.open_flags & WAS_LOCKED != 0
            && stat.vst_ino == file.ino()
            && u64::from(stat.vst_dev) == file.dev() & u64::from(u32::MAX)
    })
}

/// Elsewhere `lsof` itself names an exclusive holder.
#[cfg(not(target_os = "macos"))]
fn descriptor_was_locked(_pid: i32, _file: &std::fs::Metadata) -> bool {
    false
}

/// One entry per PID with an open descriptor, and whether lsof exposes a
/// write lock. Darwin lsof leaves the flock lock field blank.
fn parse_lsof(text: &str) -> BTreeMap<i32, bool> {
    let mut locks = BTreeMap::new();
    let mut pid = None;
    for line in text.lines() {
        if let Some(raw) = line.strip_prefix('p') {
            pid = raw.trim().parse().ok();
            if let Some(pid) = pid {
                locks.entry(pid).or_insert(false);
            }
        } else if matches!(line, "lW" | "lw") {
            if let Some(pid) = pid {
                locks.insert(pid, true);
            }
        }
    }
    locks
}

/// One `ps -o pid=,pgid=,etime=,command=` row.
fn parse_ps_line(line: &str) -> Option<Opener> {
    let mut fields = line.split_whitespace();
    let pid = fields.next()?.parse().ok()?;
    let group = fields.next()?.parse().ok()?;
    let elapsed = fields.next()?.to_owned();
    let command = fields.collect::<Vec<_>>().join(" ");
    Some(Opener {
        pid,
        group,
        elapsed,
        command,
        exclusive: false,
        holds: false,
    })
}

/// One entry per holder, or the honest unknown when there are none.
fn describe_holders(openers: &[Opener]) -> String {
    if openers.is_empty() {
        return "a process oxide cannot identify".to_owned();
    }
    openers
        .iter()
        .map(|opener| {
            format!(
                "pid {} `{}` (running {}{})",
                opener.pid,
                shown(&opener.command),
                opener.elapsed,
                if opener.holds { ", holds it" } else { "" }
            )
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn shown(command: &str) -> String {
    if command.chars().count() <= SHOWN_COMMAND {
        return command.to_owned();
    }
    let kept: String = command.chars().take(SHOWN_COMMAND).collect();
    format!("{kept}…")
}

pub(crate) fn secs(duration: Duration) -> String {
    let total = duration.as_secs();
    if total < 60 {
        format!("{total} s")
    } else {
        format!("{}m{:02}s", total / 60, total % 60)
    }
}

/// The message for a freshness check that gave up waiting while another
/// process holds the lock. Cargo acquires the package cache exclusively,
/// so a shared holder blocks it just as an exclusive one does; either mode
/// is named. `None` when no other process has the lock held, so the
/// timeout keeps its ordinary meaning. `reason` says which limit ended it.
pub(crate) fn blocked_report(lock: &Path, waited: Duration, reason: &str) -> Option<String> {
    let listed = openers(lock);
    let held = if exclusively_held(lock) {
        "held exclusively"
    } else if lock_contended(lock) && listed.as_ref().is_some_and(|holders| !holders.is_empty()) {
        // Gated on a real flock conflict, so a process that merely has
        // the file open does not read as a shared holder.
        "held under a shared lock"
    } else {
        return None;
    };
    let holders = describe_holders(&listed.unwrap_or_default());
    Some(format!(
        "oxide: Cargo's package-cache lock blocked the freshness check: the lock at {} is {held}, open by {holders}; waited {} for it, so no other slot was tried; {reason}; {RECOVERY_HINT}",
        lock.display(),
        secs(waited)
    ))
}

/// Outcome of waiting for Cargo's package-cache lock before leasing a slot.
#[derive(Debug, Eq, PartialEq)]
pub(crate) enum PreLeaseOutcome {
    /// The lock is not held exclusively (initially free or released).
    Clear,
    /// A signal arrived while waiting.
    Interrupted(i32),
    /// The wait reached a limit while another process still held the lock;
    /// carries the holder report.
    TimedOut(String),
}

/// How often the pre-lease wait looks, samples openers and repeats itself.
#[derive(Clone, Copy)]
struct Pace {
    poll: Duration,
    sample: Duration,
    heartbeat: Duration,
}

/// Wait outside admission before leasing a slot while `<CARGO_HOME>/.package-cache`
/// is held exclusively. Bounded by `wait`; returns a holder report when one of
/// its limits is reached instead of taking a slot.
pub(crate) fn wait_before_lease(
    lock: &Path,
    wait: &mut CacheWait,
    received_signal: impl FnMut() -> Option<i32>,
    on_wait: impl FnOnce() -> Result<(), String>,
) -> Result<PreLeaseOutcome, String> {
    if !exclusively_held(lock) {
        wait.clear(Instant::now());
        return Ok(PreLeaseOutcome::Clear);
    }
    on_wait()?;
    Ok(wait_for_lease_turn(
        lock,
        wait,
        Pace {
            poll: PRE_LEASE_POLL,
            sample: INTERVAL,
            heartbeat: HEARTBEAT,
        },
        received_signal,
        |line| eprintln!("{line}"),
    ))
}

#[cfg(test)]
fn wait_before_lease_with(
    lock: &Path,
    wait: &mut CacheWait,
    pace: Pace,
    received_signal: impl FnMut() -> Option<i32>,
    emit: impl FnMut(String),
) -> PreLeaseOutcome {
    if !exclusively_held(lock) {
        wait.clear(Instant::now());
        return PreLeaseOutcome::Clear;
    }
    wait_for_lease_turn(lock, wait, pace, received_signal, emit)
}

fn wait_for_lease_turn(
    lock: &Path,
    wait: &mut CacheWait,
    pace: Pace,
    mut received_signal: impl FnMut() -> Option<i32>,
    mut emit: impl FnMut(String),
) -> PreLeaseOutcome {
    let mut notices = Wait::after(wait.waited(Instant::now()));
    let mut last_sample: Option<Instant> = None;
    let mut last_openers = Vec::new();
    let sample_every = pace.sample.min(pace.heartbeat);
    // A waiting Cargo takes a released lock at once, so a poll sees it free
    // only when nobody is queued. Queue for a turn as Cargo does.
    let mut turn = queue_for_turn(lock);
    let mut had_turn = false;
    loop {
        let now = Instant::now();
        if let Some(signal) = received_signal() {
            wait.pause(now);
            return PreLeaseOutcome::Interrupted(signal);
        }
        if had_turn || !exclusively_held(lock) {
            wait.clear(now);
            if notices.clear().is_some() {
                emit(format!(
                    "oxide: Cargo's package-cache lock at {} is free (waited {})",
                    lock.display(),
                    secs(wait.waited(now))
                ));
            }
            return PreLeaseOutcome::Clear;
        }
        wait.waiting(&BTreeSet::new(), now);
        // Look again before giving up: the holder may just have changed.
        if last_sample.is_none_or(|at| now.saturating_duration_since(at) >= sample_every)
            || wait.expired(now).is_some()
        {
            last_sample = Some(now);
            let list = openers(lock).unwrap_or_default();
            if !exclusively_held(lock) {
                continue;
            }
            wait.waiting(&holding(&list), now);
            if !list.is_empty() {
                last_openers = list;
            }
            if let Some(expiry) = wait.expired(now) {
                let report = pre_lease_report(lock, wait, expiry, &last_openers, now);
                wait.pause(now);
                return PreLeaseOutcome::TimedOut(report);
            }
            if let Some(line) = pre_lease_notice(&mut notices, lock, now, pace, &last_openers) {
                emit(line);
            }
        }
        let slice = pace
            .poll
            .min(sample_every)
            .min(wait.remaining(Instant::now()));
        let _sleeping = oxide_storage::timing::span(oxide_storage::timing::Phase::OtherWait);
        match turn.as_ref().map(|turn| turn.recv_timeout(slice)) {
            Some(Ok(())) => had_turn = true,
            Some(Err(RecvTimeoutError::Timeout)) => {}
            // No turn will come, so only the polls are left.
            Some(Err(RecvTimeoutError::Disconnected)) | None => {
                turn = None;
                std::thread::sleep(slice);
            }
        }
    }
}

/// Queue for the lock behind the Cargos already waiting, and report when the
/// turn comes. The turn is a shared lock dropped at once, as each poll takes.
/// The thread sleeps in the kernel. If the wait ends first, the command ends
/// too, or the thread takes and drops its turn unobserved.
#[allow(unsafe_code, reason = "Calls libc flock")]
fn queue_for_turn(lock: &Path) -> Option<Receiver<()>> {
    use std::os::fd::AsRawFd;

    let file = std::fs::File::open(lock).ok()?;
    let (sender, receiver) = mpsc::channel();
    std::thread::Builder::new()
        .name("oxide-cargo-lock-turn".to_owned())
        .spawn(move || {
            // SAFETY: `file` stays open for the call.
            while unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH) } != 0 {
                if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
                    return;
                }
            }
            drop(file);
            let _ = sender.send(());
        })
        .ok()?;
    Some(receiver)
}

fn pre_lease_report(
    lock: &Path,
    wait: &CacheWait,
    expiry: Expiry,
    openers: &[Opener],
    now: Instant,
) -> String {
    let scope = if wait.returned_slot() {
        "in all, including the freshness check"
    } else {
        "without leasing a slot"
    };
    format!(
        "oxide: Cargo's package-cache lock at {} stayed held exclusively, open by {}; waited {} {scope}; {}; {RECOVERY_HINT}",
        lock.display(),
        describe_holders(openers),
        secs(wait.waited(now)),
        wait.reason(expiry, now)
    )
}

fn pre_lease_notice(
    notices: &mut Wait,
    lock: &Path,
    now: Instant,
    pace: Pace,
    openers: &[Opener],
) -> Option<String> {
    let pids = openers.iter().map(|opener| opener.pid).collect();
    let waited = notices.notice_within(pids, now, pace.heartbeat)?;
    Some(format!(
        "oxide: Cargo's package-cache lock at {} is held exclusively, open by {}; waiting before leasing a slot (waited {}); {RECOVERY_HINT}",
        lock.display(),
        describe_holders(openers),
        secs(waited)
    ))
}

/// What one look says about a process group and the lock.
#[derive(Debug, Eq, PartialEq)]
pub(crate) enum Look {
    /// The lock is free, or the group holds it.
    Clear,
    /// The group is queued behind these holders. The set is empty when the
    /// holder cannot be identified.
    Waiting(BTreeSet<i32>),
    /// The group has not opened the file yet, so it is not waiting for it.
    Unopened,
    /// The lock is held, but the processes using it could not be listed. The
    /// group may be waiting for the lock or hold it.
    Blind,
}

/// Whether the process group `group` is waiting on this lock: it has the
/// lock file open without holding the lock, and another process has it open
/// too. No exclusive-holding precondition: Cargo acquires the cache
/// exclusively, so even a shared holder blocks it. A cheap flock gate
/// (`lock_contended`) runs first, so a free lock never reaches `lsof`.
pub(crate) fn look(group: i32, lock: &Path) -> Look {
    if !lock_contended(lock) {
        return Look::Clear;
    }
    judge(openers(lock).as_deref(), group)
}

/// What the listed openers of a held lock say about `group`. An empty list is
/// no better than none: somebody holds the lock, so `lsof` missed it.
fn judge(openers: Option<&[Opener]>, group: i32) -> Look {
    let Some(openers) = openers.filter(|openers| !openers.is_empty()) else {
        return Look::Blind;
    };
    match classify(openers, group) {
        Verdict::Waiting(others) => Look::Waiting(holding(&others)),
        Verdict::Idle if openers.iter().any(|opener| opener.group == group) => Look::Clear,
        Verdict::Idle => Look::Unopened,
    }
}

/// The `oxide status` line for a Cargo home's package-cache lock.
pub(crate) fn status_line(home: &Path) -> String {
    let lock = package_cache(home);
    if !exclusively_held(&lock) {
        return format!("package cache lock: free ({})", lock.display());
    }
    let holders = describe_holders(&openers(&lock).unwrap_or_default());
    format!(
        "package cache lock: held exclusively ({}), open by {holders}; {RECOVERY_HINT}",
        lock.display()
    )
}

/// A background watch on one running command. While the command's process
/// group has the lock file open and another process holds the lock
/// exclusively, it names that process and the time the command has waited.
/// Dropping the watch stops it.
pub(crate) struct Watch {
    state: Arc<(Mutex<bool>, Condvar)>,
    thread: Option<JoinHandle<()>>,
}

impl Watch {
    /// `group` is the command's process group, `who` names the waiter in the
    /// line (for example "this command's Cargo"), and `earlier` is what the
    /// command already waited for this lock.
    pub(crate) fn start(group: i32, lock: PathBuf, who: &'static str, earlier: Duration) -> Self {
        let mut wait = Wait::after(earlier);
        Self::poll(move |now| {
            if let Some(line) = wait.step(group, &lock, who, now) {
                eprintln!("{line}");
            }
        })
    }

    fn poll(mut sample: impl FnMut(Instant) + Send + 'static) -> Self {
        let state = Arc::new((Mutex::new(false), Condvar::new()));
        let worker_state = Arc::clone(&state);
        let thread = std::thread::Builder::new()
            .name("oxide-cargo-lock-watch".to_owned())
            .spawn(move || {
                let (lock, condvar) = &*worker_state;
                loop {
                    if *lock.lock().expect("watch lock poisoned") {
                        break;
                    }
                    sample(Instant::now());
                    let guard = lock.lock().expect("watch lock poisoned");
                    let (guard, _) = condvar
                        .wait_timeout_while(guard, INTERVAL, |stopped| !*stopped)
                        .expect("watch lock poisoned");
                    if *guard {
                        break;
                    }
                }
            })
            .ok();
        Self { state, thread }
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        let (lock, condvar) = &*self.state;
        *lock.lock().expect("watch lock poisoned") = true;
        condvar.notify_all();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// The checkout locks a modelled command may open. Observe an existing
/// holder before spawning Cargo, so the new process opening its descriptor
/// cannot obscure which process owned the lock.
pub(crate) struct Artifacts {
    checkout: PathBuf,
    locks: Vec<Artifact>,
}

/// A modelled local build's final output members relative to checkout/target.
/// Kept separately from compatibility: Cargo's implicit host target and an
/// explicit host triple can have the same key and different output members.
#[derive(Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
pub(crate) struct CheckoutArtifacts(Vec<String>);

impl CheckoutArtifacts {
    pub(crate) fn resolve(
        invocation: &cli::Invocation,
        graph: Option<&graph::Graph>,
    ) -> Option<Self> {
        if !matches!(invocation.command.as_str(), "build" | "run")
            || !invocation.declared_outputs.is_empty()
            || !invocation.artifacts.is_empty()
            || invocation.glibc.is_some()
            || ["--artifact-dir", "--out-dir"]
                .iter()
                .any(|flag| cli::flag_value_os(&invocation.cargo_args, flag).is_some())
        {
            return None;
        }
        let targets = match graph {
            Some(graph) => graph.targets.clone(),
            None => graph::cargo_targets(&invocation.cargo_args, &std::env::current_dir().ok()?)?,
        };
        let profile = layout::cargo_profile_directory(
            &invocation.command,
            invocation.profile,
            invocation.explicit_profile,
        );
        if targets.is_empty() {
            return Some(Self(vec![profile.to_owned()]));
        }
        let mut members = Vec::new();
        for target in targets {
            let name = artifact_target_member(&target)?;
            members.push(format!("{name}/{profile}"));
        }
        members.sort_unstable();
        members.dedup();
        Some(Self(members))
    }
}

fn artifact_target_member(target: &str) -> Option<&str> {
    let path = Path::new(target);
    let name = if path.extension().is_some_and(|ext| ext == "json") {
        path.file_stem()?.to_str()?
    } else {
        target
    };
    (name != "host-tuple" && layout::plain_triple(name)).then_some(name)
}

impl Artifacts {
    pub(crate) fn before_spawn(
        checkout: &Path,
        invocation: &cli::Invocation,
        graph: Option<&graph::Graph>,
    ) -> Option<Self> {
        if invocation.uses_slot_test_target() || !cli::models_profile_outputs(&invocation.command) {
            return None;
        }
        let targets = if let Some(graph) = graph {
            graph.targets.clone()
        } else {
            std::env::current_dir()
                .ok()
                .and_then(|cwd| graph::cargo_targets(&invocation.cargo_args, &cwd))
                .unwrap_or_default()
        };
        let root = checkout.join("target");
        let profile = layout::cargo_profile_directory(
            &invocation.command,
            invocation.profile,
            invocation.explicit_profile,
        );
        let mut dirs: Vec<_> = targets
            .iter()
            .take(layout::MAX_MEMBERS)
            .filter_map(|target| artifact_target_member(target).map(|name| root.join(name)))
            .collect();
        // Cargo creates the host layout before any explicit target layouts,
        // even when the command requested only cross targets.
        dirs.insert(0, root);
        let locks: Vec<_> = dirs
            .iter()
            .flat_map(|dir| {
                [".cargo-artifact-lock", ".cargo-lock"]
                    .map(|file| Artifact::observe(dir.join(profile).join(file)))
            })
            .collect();
        Some(Self {
            checkout: checkout.to_path_buf(),
            locks,
        })
    }

    pub(crate) fn watch(mut self, group: i32) -> Watch {
        Watch::poll(move |now| {
            for lock in &mut self.locks {
                if let Some(line) = lock.step(group, &self.checkout, now) {
                    eprintln!("{line}");
                }
            }
        })
    }
}

struct Artifact {
    path: PathBuf,
    holder: Option<i32>,
    acquired: bool,
    wait: Wait,
}

impl Artifact {
    fn observe(path: PathBuf) -> Self {
        let mut artifact = Self {
            path,
            holder: None,
            acquired: false,
            wait: Wait::default(),
        };
        artifact.sample();
        artifact
    }

    fn sample(&mut self) -> Vec<Opener> {
        if !artifact_exclusively_held(&self.path) {
            self.holder = None;
            return Vec::new();
        }
        let openers = openers(&self.path).unwrap_or_default();
        self.holder = observed_holder(self.holder, &openers);
        openers
    }

    fn step(&mut self, group: i32, checkout: &Path, now: Instant) -> Option<String> {
        if self.acquired {
            return None;
        }
        let openers = self.sample();
        let holder = openers
            .iter()
            .find(|opener| Some(opener.pid) == self.holder);
        // A modelled Cargo compile acquires this directory once. After it
        // acquires the lock there is no further wait to poll on this path.
        self.acquired = holder.is_some_and(|opener| opener.group == group);
        if let Some(holder) =
            holder.filter(|_| !self.acquired && openers.iter().any(|opener| opener.group == group))
        {
            let waited = self.wait.notice(vec![holder.pid], now)?;
            return Some(format!(
                "oxide: waiting on Cargo's artifact-directory lock in {}, held by {} (waited {})",
                checkout.display(),
                describe_holders(std::slice::from_ref(holder)),
                secs(waited)
            ));
        }
        self.wait.clear().map(|since| {
            format!(
                "oxide: no longer waiting on Cargo's artifact-directory lock in {} (waited {})",
                checkout.display(),
                secs(now.duration_since(since))
            )
        })
    }
}

// Checkout files can be replaced by another tool. A foreign FIFO, symlink
// or directory is no evidence of a Cargo lock and must not block observation.
fn artifact_exclusively_held(lock: &Path) -> bool {
    let Ok(file) = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(lock)
    else {
        return false;
    };
    file.metadata().is_ok_and(|metadata| metadata.is_file())
        && matches!(flock_shared_nonblocking(&file), Ok(false))
}

// The caller observed an exclusive flock conflict. An explicit write lock,
// or a sole opener, identifies its holder. Track that holder while its
// descriptor is visible. Several new openers alone cannot tell us who holds it.
fn observed_holder(previous: Option<i32>, openers: &[Opener]) -> Option<i32> {
    let mut locked = openers.iter().filter(|opener| opener.exclusive);
    match (locked.next(), locked.next(), openers) {
        (Some(holder), None, _) | (None, None, [holder]) => Some(holder.pid),
        (None, None, many) => previous.filter(|pid| many.iter().any(|opener| opener.pid == *pid)),
        _ => None,
    }
}

/// What one look at the lock means for the watched command.
#[derive(Debug, Eq, PartialEq)]
enum Verdict {
    /// Not waiting: the lock is free, or the command does not use it.
    Idle,
    /// Waiting behind these processes (pid, command, elapsed) of others.
    Waiting(Vec<Opener>),
}

/// The command's group must have the file open (it uses the cache) and some
/// other process must too (the exclusive holder, or a process queued behind
/// it). A group that holds the lock, or is its only opener, is not waiting.
fn classify(openers: &[Opener], group: i32) -> Verdict {
    let (own, others): (Vec<&Opener>, Vec<&Opener>) =
        openers.iter().partition(|opener| opener.group == group);
    if own.is_empty() || others.is_empty() || own.iter().any(|opener| opener.holds) {
        return Verdict::Idle;
    }
    Verdict::Waiting(others.into_iter().cloned().collect())
}

/// Tracks one watched command's wait across looks, so each change and each
/// heartbeat prints once.
#[derive(Default)]
struct Wait {
    /// Waiting time before this watch began, included in what it prints.
    earlier: Duration,
    since: Option<Instant>,
    shown: Option<(Vec<i32>, Instant)>,
}

impl Wait {
    fn after(earlier: Duration) -> Self {
        Self {
            earlier,
            ..Self::default()
        }
    }

    fn clear(&mut self) -> Option<Instant> {
        self.shown = None;
        self.since.take()
    }

    fn notice(&mut self, pids: Vec<i32>, now: Instant) -> Option<Duration> {
        self.notice_within(pids, now, HEARTBEAT)
    }

    fn notice_within(
        &mut self,
        pids: Vec<i32>,
        now: Instant,
        heartbeat: Duration,
    ) -> Option<Duration> {
        let since = *self.since.get_or_insert(now);
        if self.shown.as_ref().is_some_and(|(shown, at)| {
            let quiet = if *shown == pids {
                heartbeat
            } else {
                CHANGE_GAP.min(heartbeat)
            };
            now.duration_since(*at) < quiet
        }) {
            return None;
        }
        self.shown = Some((pids, now));
        Some(self.earlier + now.duration_since(since))
    }

    fn step(&mut self, group: i32, lock: &Path, who: &str, now: Instant) -> Option<String> {
        // Cheap gate first: `lsof` runs only while some holder contends
        // the lock, so a free lock costs no process spawn per tick. The
        // gate covers shared holders too (see `lock_contended`).
        if !lock_contended(lock) {
            let since = self.clear()?;
            return Some(format!(
                "oxide: {who} is no longer waiting on Cargo's package cache lock at {} (waited {})",
                lock.display(),
                secs(self.earlier + now.duration_since(since))
            ));
        }
        // Without `lsof` there is no way to tell who is waiting, so say nothing.
        let openers = openers(lock)?;
        let others = match classify(&openers, group) {
            Verdict::Idle => {
                let since = self.clear()?;
                return Some(format!(
                    "oxide: {who} is no longer waiting on Cargo's package cache lock at {} (waited {})",
                    lock.display(),
                    secs(self.earlier + now.duration_since(since))
                ));
            }
            Verdict::Waiting(others) => others,
        };
        let waited = self.notice(others.iter().map(|opener| opener.pid).collect(), now)?;
        let held = if exclusively_held(lock) {
            "held exclusively"
        } else {
            "held under a shared lock"
        };
        Some(format!(
            "oxide: {who} is waiting on Cargo's package cache lock at {}: {held}, open by {}; waited {}; {RECOVERY_HINT}",
            lock.display(),
            describe_holders(&others),
            secs(waited)
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache_wait::Limits;
    use crate::store::flock_nonblocking;
    use std::fs::OpenOptions;

    /// A fixture directory removed when the test ends.
    struct Fixture(PathBuf);

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn lock_file(label: &str) -> (Fixture, PathBuf) {
        let dir = crate::test_fixture::temp_dir().join(format!("cargo-lock-{label}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("fixture directory");
        let path = dir.join(LOCK_FILE);
        std::fs::write(&path, b"").expect("fixture lock file");
        (Fixture(dir), path)
    }

    fn opener(pid: i32, group: i32, command: &str) -> Opener {
        Opener {
            pid,
            group,
            elapsed: "01:02".to_owned(),
            command: command.to_owned(),
            exclusive: false,
            holds: false,
        }
    }

    #[test]
    fn an_absent_lock_file_is_not_held() {
        let missing = crate::test_fixture::temp_dir().join("cargo-lock-absent/.package-cache");
        assert!(!exclusively_held(&missing));
    }

    #[test]
    fn only_an_exclusive_holder_counts_as_held() {
        let (_fixture, path) = lock_file("modes");
        let shared = OpenOptions::new().read(true).open(&path).expect("open");
        assert!(flock_shared_nonblocking(&shared).expect("shared"));
        // Another shared reader does not make the lock exclusively held.
        assert!(!exclusively_held(&path));
        drop(shared);

        let exclusive = OpenOptions::new().read(true).open(&path).expect("open");
        assert!(flock_nonblocking(&exclusive).expect("exclusive"));
        assert!(exclusively_held(&path));
        drop(exclusive);
        assert!(!exclusively_held(&path));
    }

    /// The gate before `lsof`: free is uncontended, and either holding
    /// mode contends it, so waiter detection spawns nothing while free.
    #[test]
    fn either_holding_mode_contends_the_gate_but_a_free_lock_does_not() {
        let (_fixture, path) = lock_file("gate");
        assert!(!lock_contended(&path));

        // Kernel lock release after a close is not always instant under
        // load, so wait for the condition instead of asserting past it.
        let assert_free = |path: &Path| {
            let limit = Instant::now() + Duration::from_secs(5);
            while lock_contended(path) {
                assert!(Instant::now() < limit, "lock still contended after release");
                std::thread::sleep(Duration::from_millis(10));
            }
        };

        let shared = OpenOptions::new().read(true).open(&path).expect("open");
        assert!(flock_shared_nonblocking(&shared).expect("shared"));
        assert!(lock_contended(&path));
        drop(shared);
        assert_free(&path);

        let exclusive = OpenOptions::new().read(true).open(&path).expect("open");
        assert!(flock_nonblocking(&exclusive).expect("exclusive"));
        assert!(lock_contended(&path));
        drop(exclusive);
        assert_free(&path);

        // An open but unlocked descriptor does not contend it.
        let merely_open = OpenOptions::new().read(true).open(&path).expect("open");
        assert!(!lock_contended(&path));
        drop(merely_open);
    }

    #[test]
    fn lsof_pids_are_read_once_each() {
        assert_eq!(
            parse_lsof("p123\nf4\nl \np45\nf8\nlW\np123\nf5\n"),
            BTreeMap::from([(45, true), (123, false)])
        );
        assert!(parse_lsof("").is_empty());
    }

    #[test]
    fn ps_rows_keep_the_whole_command() {
        let row = "  4242  4200  01:02:03 cargo update --workspace";
        assert_eq!(
            parse_ps_line(row),
            Some(Opener {
                pid: 4242,
                group: 4200,
                elapsed: "01:02:03".to_owned(),
                command: "cargo update --workspace".to_owned(),
                exclusive: false,
                holds: false,
            })
        );
        assert_eq!(parse_ps_line("not a row"), None);
    }

    #[test]
    fn a_wait_names_the_holder_and_the_elapsed_time() {
        let line = format!(
            "oxide: this command's Cargo is waiting on Cargo's package cache lock at /h/.package-cache: held exclusively, open by {}; waited {}",
            describe_holders(&[opener(4242, 9, "cargo update --workspace")]),
            secs(Duration::from_secs(754))
        );
        assert!(line.contains("pid 4242 `cargo update --workspace` (running 01:02)"));
        assert!(line.ends_with("waited 12m34s"));
        assert_eq!(describe_holders(&[]), "a process oxide cannot identify");
    }

    #[test]
    fn a_command_that_holds_the_lock_itself_is_not_waiting() {
        let own = [opener(10, 10, "cargo build")];
        assert_eq!(classify(&own, 10), Verdict::Idle);
        // Another process with the file open while nothing of the group is
        // using it is not this command's wait either.
        let unrelated = [opener(20, 20, "cargo test")];
        assert_eq!(classify(&unrelated, 10), Verdict::Idle);
    }

    #[test]
    fn a_command_using_the_cache_behind_another_holder_is_waiting() {
        let openers = [
            opener(10, 10, "cargo build"),
            opener(4242, 4242, "cargo update"),
        ];
        assert_eq!(
            classify(&openers, 10),
            Verdict::Waiting(vec![opener(4242, 4242, "cargo update")])
        );
    }

    #[test]
    fn a_held_lock_without_listed_openers_is_a_blind_look() {
        assert_eq!(judge(None, 10), Look::Blind);
        assert_eq!(judge(Some(&[]), 10), Look::Blind);
        let other = opener(20, 20, "cargo update");
        assert_eq!(
            judge(Some(std::slice::from_ref(&other)), 10),
            Look::Unopened
        );
        let own = opener(10, 10, "cargo metadata");
        assert_eq!(judge(Some(std::slice::from_ref(&own)), 10), Look::Clear);
        assert_eq!(
            judge(Some(&[own, other]), 10),
            Look::Waiting(BTreeSet::new())
        );
    }

    #[test]
    fn a_long_command_is_cut_for_display() {
        let long = "x".repeat(SHOWN_COMMAND + 5);
        assert_eq!(shown(&long).chars().count(), SHOWN_COMMAND + 1);
        assert_eq!(shown("cargo build"), "cargo build");
    }

    #[test]
    fn a_blocked_report_exists_only_while_the_lock_is_held() {
        let (_fixture, path) = lock_file("report");
        assert!(blocked_report(&path, Duration::from_secs(60), "why").is_none());
        let exclusive = OpenOptions::new().read(true).open(&path).expect("open");
        assert!(flock_nonblocking(&exclusive).expect("exclusive"));
        let report = blocked_report(&path, Duration::from_secs(60), "why").expect("held");
        assert!(report.contains("held exclusively"), "{report}");
        assert!(report.contains("no other slot was tried"), "{report}");
        assert!(report.contains(RECOVERY_HINT), "{report}");
        drop(exclusive);
    }

    struct LockHolder(std::process::Child);

    impl Drop for LockHolder {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn spawn_exclusive_holder(lock: &Path, hold: Duration) -> (LockHolder, i32) {
        let ready = lock.with_file_name("holder-ready");
        let _ = std::fs::remove_file(&ready);
        let child = Command::new("python3")
            .args([
                "-c",
                "import fcntl,sys,time; f=open(sys.argv[1],'r+'); \
                 fcntl.flock(f, fcntl.LOCK_EX); \
                 open(sys.argv[3],'w').write('x'); time.sleep(float(sys.argv[2]))",
            ])
            .arg(lock)
            .arg(hold.as_secs_f64().to_string())
            .arg(&ready)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("fixture lock holder");
        let limit = Instant::now() + Duration::from_secs(10);
        while !ready.exists() {
            assert!(Instant::now() < limit, "fixture holder never took the lock");
            std::thread::sleep(Duration::from_millis(10));
        }
        let pid = i32::try_from(child.id()).expect("child pid fits in i32");
        (LockHolder(child), pid)
    }

    #[test]
    fn status_line_names_holder_and_recovery_when_exclusively_held() {
        let (fixture, path) = lock_file("status");
        let free = status_line(&fixture.0);
        assert!(free.starts_with("package cache lock: free "), "{free}");
        assert!(!free.contains("to recover:"), "{free}");

        let (_holder, pid) = spawn_exclusive_holder(&path, Duration::from_secs(30));
        let held = status_line(&fixture.0);
        assert!(
            held.contains("package cache lock: held exclusively"),
            "{held}"
        );
        assert!(held.contains(&format!("open by pid {pid} ")), "{held}");
        assert!(held.contains(RECOVERY_HINT), "{held}");
    }

    #[test]
    fn in_slot_watch_includes_recovery_guidance() {
        use std::os::unix::process::CommandExt;

        let (_fixture, path) = lock_file("in-slot-watch");
        let (_holder, holder_pid) = spawn_exclusive_holder(&path, Duration::from_secs(30));
        // A separate child in its own process group opening and waiting on the
        // lock lets Wait::step classify the group as waiting behind `holder_pid`.
        let waiter = Command::new("python3")
            .args([
                "-c",
                "import fcntl,sys,time; f=open(sys.argv[1],'r+'); fcntl.flock(f, fcntl.LOCK_EX); time.sleep(10)",
            ])
            .arg(&path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .expect("fixture waiter");
        let waiter_guard = LockHolder(waiter);
        let group = i32::try_from(waiter_guard.0.id()).expect("group id fits in i32");
        let mut wait = Wait::default();
        let limit = Instant::now() + Duration::from_secs(10);
        let line = loop {
            if let Some(line) = wait.step(group, &path, "this command's Cargo", Instant::now()) {
                break line;
            }
            assert!(
                Instant::now() < limit,
                "in-slot waiter never appeared in lsof"
            );
            std::thread::sleep(Duration::from_millis(20));
        };
        assert!(
            line.contains("waiting on Cargo's package cache lock"),
            "{line}"
        );
        assert!(
            line.contains(&format!("open by pid {holder_pid} ")),
            "{line}"
        );
        assert!(line.contains(RECOVERY_HINT), "{line}");
    }

    #[test]
    fn pre_lease_wait_repeats_with_growing_age_and_times_out_with_holder_report() {
        let (_fixture, path) = lock_file("pre-lease-timeout");
        let (_holder, holder_pid) = spawn_exclusive_holder(&path, Duration::from_secs(30));

        let mut lines = Vec::new();
        // Sample and heartbeat well inside the deadline: a slow probe
        // stretches the cadence, and a repeated line must land before the
        // deadline ends the wait.
        let outcome = wait_before_lease_with(
            &path,
            &mut CacheWait::new(Some(Instant::now() + Duration::from_millis(2400))),
            Pace {
                poll: Duration::from_millis(100),
                sample: Duration::from_millis(200),
                heartbeat: Duration::from_millis(200),
            },
            || None,
            |line| lines.push(line),
        );
        assert!(
            lines.len() >= 2,
            "expected repeated wait lines with growing age, got {lines:?}"
        );
        assert!(lines[0].contains("waited 0 s"), "{lines:?}");
        assert!(
            lines
                .iter()
                .skip(1)
                .any(|line| line.contains("waited 1 s") || line.contains("waited 2 s")),
            "expected a growing wait age in repeated lines: {lines:?}"
        );
        for line in &lines {
            assert!(line.contains(&path.display().to_string()), "{line}");
            assert!(
                line.contains(&format!("open by pid {holder_pid} ")),
                "{line}"
            );
            assert!(line.contains("waiting before leasing a slot"), "{line}");
            assert!(!line.contains("oxide: waiting for "), "{line}");
            assert!(line.contains(RECOVERY_HINT), "{line}");
        }
        match outcome {
            PreLeaseOutcome::TimedOut(report) => {
                assert!(report.contains(&path.display().to_string()), "{report}");
                assert!(report.contains("stayed held exclusively"), "{report}");
                assert!(
                    report.contains(&format!("open by pid {holder_pid} ")),
                    "{report}"
                );
                assert!(report.contains("without leasing a slot"), "{report}");
                assert!(report.contains(RECOVERY_HINT), "{report}");
            }
            other => panic!("expected PreLeaseOutcome::TimedOut, got {other:?}"),
        }
    }

    #[test]
    fn pre_lease_wait_clears_after_release_and_honors_signal() {
        let (_fixture, path) = lock_file("pre-lease-release");
        // Release the holder only after the waiter announces its wait.
        let (holder, _holder_pid) = spawn_exclusive_holder(&path, Duration::from_secs(30));
        let mut holder = Some(holder);
        let mut lines = Vec::new();
        let outcome = wait_before_lease_with(
            &path,
            &mut CacheWait::new(Some(Instant::now() + Duration::from_secs(10))),
            QUICK,
            || None,
            |line| {
                if line.contains("waiting before leasing a slot") {
                    drop(holder.take());
                }
                lines.push(line);
            },
        );
        drop(holder);
        assert_eq!(outcome, PreLeaseOutcome::Clear);
        assert!(
            lines
                .iter()
                .any(|line| line.contains("waiting before leasing a slot")),
            "{lines:?}"
        );
        assert!(
            lines
                .last()
                .is_some_and(|line| line.contains("is free (waited ")),
            "{lines:?}"
        );

        // Signal cancels immediately.
        let (_holder, _) = spawn_exclusive_holder(&path, Duration::from_secs(30));
        let interrupted = wait_before_lease_with(
            &path,
            &mut CacheWait::new(Some(Instant::now() + Duration::from_secs(10))),
            QUICK,
            || Some(2),
            |_| {},
        );
        assert_eq!(interrupted, PreLeaseOutcome::Interrupted(2));
    }

    #[test]
    fn wait_notice_repeats_at_heartbeat_and_on_holder_change() {
        let mut wait = Wait::default();
        let start = Instant::now();
        assert_eq!(wait.notice(vec![10], start), Some(Duration::ZERO));
        assert_eq!(wait.notice(vec![10], start + Duration::from_secs(15)), None);
        assert_eq!(wait.notice(vec![10], start + HEARTBEAT), Some(HEARTBEAT));
        // Changed openers print inside the heartbeat, but not once per turn.
        assert_eq!(
            wait.notice(vec![10, 20], start + HEARTBEAT + Duration::from_secs(1)),
            None
        );
        assert_eq!(
            wait.notice(vec![10, 20], start + HEARTBEAT + CHANGE_GAP),
            Some(HEARTBEAT + CHANGE_GAP)
        );
        // Time waited before this watch began is part of what it prints.
        let mut resumed = Wait::after(Duration::from_secs(7));
        assert_eq!(
            resumed.notice(vec![10], start),
            Some(Duration::from_secs(7))
        );
    }

    const QUICK: Pace = Pace {
        poll: Duration::from_millis(50),
        sample: Duration::from_millis(200),
        heartbeat: HEARTBEAT,
    };

    /// Start a process that takes the lock exclusively as soon as it can, holds
    /// it for a second and repeats this `rounds` times. The pause lets the next
    /// waiter in: a process that relocks at once can overtake it.
    fn queue_holder(lock: &Path, rounds: u32) -> LockHolder {
        let child = Command::new("python3")
            .args([
                "-c",
                "import fcntl,sys,time\n\
                 for _ in range(int(sys.argv[2])):\n \
                 with open(sys.argv[1],'r+') as f:\n  \
                 fcntl.flock(f, fcntl.LOCK_EX); time.sleep(1)\n \
                 time.sleep(.05)",
            ])
            .arg(lock)
            .arg(rounds.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("fixture queue member");
        LockHolder(child)
    }

    /// Start a process that queues for the lock, holds it once for `hold`
    /// when its turn comes, then exits. It writes `ready` as its last step
    /// before the blocking `flock`, so the file's appearance means the
    /// process is entering the kernel queue, not merely holding the file open.
    fn queued_once(lock: &Path, ready: &Path, hold: Duration) -> LockHolder {
        let child = Command::new("python3")
            .args([
                "-c",
                "import fcntl,sys,time\n\
                 f=open(sys.argv[1],'r+')\n\
                 open(sys.argv[2],'w').write('x')\n\
                 fcntl.flock(f, fcntl.LOCK_EX); time.sleep(float(sys.argv[3]))",
            ])
            .arg(lock)
            .arg(ready)
            .arg(hold.as_secs_f64().to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("fixture queue member");
        LockHolder(child)
    }

    /// Wait until a fixture process writes its ready file.
    fn await_ready(ready: &Path) {
        let limit = Instant::now() + Duration::from_secs(10);
        while !ready.exists() {
            assert!(Instant::now() < limit, "fixture member never queued");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Wait until `count` processes have the lock file open and one holds it.
    fn await_queue(lock: &Path, count: usize) {
        let limit = Instant::now() + Duration::from_secs(10);
        while !openers(lock).is_some_and(|list| list.len() >= count && !holding(&list).is_empty()) {
            assert!(Instant::now() < limit, "the fixture queue never formed");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn short_limits(stalled: Duration) -> Limits {
        Limits {
            stalled,
            total: Duration::from_secs(60),
            keep_slot: Duration::from_secs(5),
        }
    }

    /// The holder is told apart from a waiter, which has the file open too.
    /// This guards the undocumented Darwin flag `descriptor_was_locked` reads.
    #[test]
    fn the_holder_is_told_apart_from_a_waiter() {
        let (_fixture, path) = lock_file("holder-identity");
        let (holder, holder_pid) = spawn_exclusive_holder(&path, Duration::from_secs(60));
        let waiter = queue_holder(&path, 60);
        let waiter_pid = i32::try_from(waiter.0.id()).expect("pid");
        await_queue(&path, 2);
        let list = openers(&path).expect("lsof");
        assert_eq!(holding(&list), BTreeSet::from([holder_pid]));
        assert_eq!(list[0].pid, holder_pid, "the holder is named first");
        assert!(describe_holders(&list[..1]).ends_with(", holds it)"));
        // Groups: both fixtures share this test's group, so classify by hand.
        let regroup = |own: i32| -> Vec<Opener> {
            list.iter()
                .cloned()
                .map(|mut opener| {
                    opener.group = i32::from(opener.pid == own);
                    opener
                })
                .collect()
        };
        assert_eq!(classify(&regroup(holder_pid), 1), Verdict::Idle);
        assert!(matches!(
            classify(&regroup(waiter_pid), 1),
            Verdict::Waiting(_)
        ));
        drop(holder);
        let limit = Instant::now() + Duration::from_secs(10);
        while openers(&path).map(|list| holding(&list)) != Some(BTreeSet::from([waiter_pid])) {
            assert!(Instant::now() < limit, "the next holder was never seen");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Short holders in turn, longer together than the no-progress limit.
    /// Members queue behind a long starter hold; each writes a ready file as
    /// its last step before blocking in `flock`, and the starter is ended at
    /// the wait's first sampled line. Their turns therefore start queued
    /// ahead of the wait's own turn, and probe/start-up time before the wait
    /// cannot shorten the measured queue.
    #[test]
    fn a_moving_queue_outlasts_the_no_progress_limit() {
        let (_fixture, path) = lock_file("moving-queue");
        let (starter, _pid) = spawn_exclusive_holder(&path, Duration::from_secs(60));
        let mut starter = Some(starter);
        let _queue: Vec<_> = (0..5)
            .map(|i| {
                let ready = path.with_file_name(format!("member-{i}.ready"));
                let holder = queued_once(&path, &ready, Duration::from_secs(2));
                await_ready(&ready);
                holder
            })
            .collect();
        let stalled = Duration::from_secs(4);
        let mut wait = CacheWait::with_limits(None, short_limits(stalled));
        let outcome = wait_before_lease_with(
            &path,
            &mut wait,
            QUICK,
            || None,
            |_line| {
                if starter.is_some() {
                    // The first line follows the wait's first sample: every
                    // member signalled before its blocking flock, a sample
                    // cycle ago. Ending the starter lets their turns run.
                    drop(starter.take());
                }
            },
        );
        assert_eq!(outcome, PreLeaseOutcome::Clear);
        let waited = wait.waited(Instant::now());
        assert!(waited > stalled, "waited only {waited:?}");
    }

    /// A queue that never empties hides every turn from the polls. The wait
    /// still ends, because it queues for a turn of its own.
    #[test]
    fn a_queue_that_never_empties_still_gives_a_turn() {
        let (_fixture, path) = lock_file("standing-queue");
        let _queue: Vec<_> = (0..3).map(|_| queue_holder(&path, 60)).collect();
        await_queue(&path, 3);
        let mut wait = CacheWait::with_limits(None, short_limits(Duration::from_secs(20)));
        let outcome = wait_before_lease_with(&path, &mut wait, QUICK, || None, |_| {});
        assert_eq!(outcome, PreLeaseOutcome::Clear);
        assert!(wait.waited(Instant::now()) < Duration::from_secs(20));
    }

    #[test]
    fn a_stuck_holder_ends_the_wait_at_the_no_progress_limit() {
        let (_fixture, path) = lock_file("stuck-holder");
        let (_holder, pid) = spawn_exclusive_holder(&path, Duration::from_secs(60));
        // A waiter behind it is not progress, and is not named as the holder.
        let _waiter = queue_holder(&path, 1);
        await_queue(&path, 2);
        let mut wait = CacheWait::with_limits(None, short_limits(Duration::from_secs(2)));
        let started = Instant::now();
        let outcome = wait_before_lease_with(&path, &mut wait, QUICK, || None, |_| {});
        assert!(started.elapsed() < Duration::from_secs(10));
        let PreLeaseOutcome::TimedOut(report) = outcome else {
            panic!("expected a refusal, got {outcome:?}");
        };
        assert!(report.contains(&format!("open by pid {pid} ")), "{report}");
        assert_eq!(report.matches("holds it").count(), 1, "{report}");
        assert!(
            report.contains("the holder did not change for "),
            "{report}"
        );
    }
}
