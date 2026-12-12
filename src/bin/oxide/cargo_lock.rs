//! Cargo's package-cache lock: whether another process holds it, who has it
//! open, and what a waiting command says about that.
//!
//! Cargo takes `<CARGO_HOME>/.package-cache` with `flock` for its registry
//! work, so one long `cargo update` can stall every Cargo sharing the home.
//! Oxide cannot bound another Cargo's lock. It can name the lock and the
//! processes that have it open, time its own wait, and refuse to fall back to
//! a slot that waits behind the same lock. Holders come from `lsof` and `ps`:
//! a process they cannot name is reported as unknown, never guessed.
//!
//! Owning contract: `docs/knowledge/contracts/workflow.md` (Cargo home).

use crate::cargo_home;
use crate::store::{flock_nonblocking, flock_shared_nonblocking};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Cargo's lock file under a Cargo home.
const LOCK_FILE: &str = ".package-cache";
/// How often a watch looks at the lock while a command runs.
const INTERVAL: Duration = Duration::from_secs(1);
/// How often an unchanged wait is repeated with its elapsed time.
const HEARTBEAT: Duration = Duration::from_secs(30);
/// Command text shown for a holder, cut to keep one line readable.
const SHOWN_COMMAND: usize = 100;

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
}

/// The processes with the lock file open, excluding Oxide itself. `None`
/// when `lsof` cannot be run.
fn openers(lock: &Path) -> Option<Vec<Opener>> {
    let listed = Command::new("lsof")
        .args(["-nP", "-w", "-Fp"])
        .arg(lock)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    // `lsof` exits 1 when nothing has the file open, which is an empty list.
    let own = i32::try_from(std::process::id()).ok();
    let pids: Vec<String> = parse_lsof_pids(&String::from_utf8_lossy(&listed.stdout))
        .into_iter()
        .filter(|pid| Some(*pid) != own)
        .map(|pid| pid.to_string())
        .collect();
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
    Some(
        String::from_utf8_lossy(&described.stdout)
            .lines()
            .filter_map(parse_ps_line)
            .collect(),
    )
}

/// The pids in `lsof -Fp` output: one `p<pid>` line per process.
fn parse_lsof_pids(text: &str) -> Vec<i32> {
    let mut pids: Vec<i32> = text
        .lines()
        .filter_map(|line| line.strip_prefix('p')?.trim().parse().ok())
        .collect();
    pids.sort_unstable();
    pids.dedup();
    pids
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
                "pid {} `{}` (running {})",
                opener.pid,
                shown(&opener.command),
                opener.elapsed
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

fn secs(duration: Duration) -> String {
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
/// timeout keeps its ordinary meaning.
pub(crate) fn blocked_report(lock: &Path, waited: Duration) -> Option<String> {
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
        "oxide: Cargo's package-cache lock blocked the freshness check: the lock at {} is {held}, open by {holders}; waited {} for it, so no other slot was tried; retry when the lock is released",
        lock.display(),
        secs(waited)
    ))
}

/// Whether the process group `group` is waiting on this lock: it has the
/// lock file open and another process has it open too, so the group is
/// queued behind that holder. No exclusive-holding precondition: Cargo
/// acquires the cache exclusively, so even a shared holder blocks it. A
/// cheap flock gate (`lock_contended`) runs first, so a free lock never
/// reaches `lsof`. Without `lsof` there is no way to tell, so this reports
/// false and the caller keeps its ordinary clock.
pub(crate) fn waiting_on_lock(group: i32, lock: &Path) -> bool {
    if !lock_contended(lock) {
        return false;
    }
    let Some(openers) = openers(lock) else {
        return false;
    };
    matches!(classify(&openers, group), Verdict::Waiting(_))
}

/// The `oxide status` line for a Cargo home's package-cache lock.
pub(crate) fn status_line(home: &Path) -> String {
    let lock = package_cache(home);
    if !exclusively_held(&lock) {
        return format!("package cache lock: free ({})", lock.display());
    }
    let holders = describe_holders(&openers(&lock).unwrap_or_default());
    format!(
        "package cache lock: held exclusively ({}), open by {holders}",
        lock.display()
    )
}

/// A background watch on one running command. While the command's process
/// group has the lock file open and another process holds the lock
/// exclusively, it names that process and the time the command has waited.
/// Dropping the watch stops it.
pub(crate) struct Watch {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Watch {
    /// `group` is the command's process group, `who` names the waiter in the
    /// line (for example "this command's Cargo").
    pub(crate) fn start(group: i32, lock: PathBuf, who: &'static str) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let thread = std::thread::Builder::new()
            .name("oxide-cargo-lock-watch".to_owned())
            .spawn(move || run(group, &lock, who, &flag))
            .ok();
        Self { stop, thread }
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn run(group: i32, lock: &Path, who: &str, stop: &AtomicBool) {
    let mut wait = Wait::default();
    while !stop.load(Ordering::Relaxed) {
        if let Some(line) = wait.step(group, lock, who, Instant::now()) {
            eprintln!("{line}");
        }
        // Sleep in short slices so a dropped watch returns promptly.
        let until = Instant::now() + INTERVAL;
        while Instant::now() < until && !stop.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(50));
        }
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
/// it). A group that is itself the only opener is holding the lock, not
/// waiting on it.
fn classify(openers: &[Opener], group: i32) -> Verdict {
    let (own, others): (Vec<&Opener>, Vec<&Opener>) =
        openers.iter().partition(|opener| opener.group == group);
    if own.is_empty() || others.is_empty() {
        return Verdict::Idle;
    }
    Verdict::Waiting(others.into_iter().cloned().collect())
}

/// Tracks one watched command's wait across looks, so each change and each
/// heartbeat prints once.
#[derive(Default)]
struct Wait {
    since: Option<Instant>,
    shown: Option<(Vec<i32>, Instant)>,
}

impl Wait {
    fn step(&mut self, group: i32, lock: &Path, who: &str, now: Instant) -> Option<String> {
        // Cheap gate first: `lsof` runs only while some holder contends
        // the lock, so a free lock costs no process spawn per tick. The
        // gate covers shared holders too (see `lock_contended`).
        if !lock_contended(lock) {
            self.shown = None;
            let since = self.since.take()?;
            return Some(format!(
                "oxide: {who} is no longer waiting on Cargo's package cache lock at {} (waited {})",
                lock.display(),
                secs(now.duration_since(since))
            ));
        }
        // Without `lsof` there is no way to tell who is waiting, so say nothing.
        let openers = openers(lock)?;
        let others = match classify(&openers, group) {
            Verdict::Idle => {
                self.shown = None;
                let since = self.since.take()?;
                return Some(format!(
                    "oxide: {who} is no longer waiting on Cargo's package cache lock at {} (waited {})",
                    lock.display(),
                    secs(now.duration_since(since))
                ));
            }
            Verdict::Waiting(others) => others,
        };
        let since = *self.since.get_or_insert(now);
        let pids: Vec<i32> = others.iter().map(|opener| opener.pid).collect();
        let due = match &self.shown {
            Some((shown, at)) => *shown != pids || now.duration_since(*at) >= HEARTBEAT,
            None => true,
        };
        if !due {
            return None;
        }
        self.shown = Some((pids, now));
        let held = if exclusively_held(lock) {
            "held exclusively"
        } else {
            "held under a shared lock"
        };
        Some(format!(
            "oxide: {who} is waiting on Cargo's package cache lock at {}: {held}, open by {}; waited {}",
            lock.display(),
            describe_holders(&others),
            secs(now.duration_since(since))
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
        assert_eq!(parse_lsof_pids("p123\np45\np123\nf4\n"), vec![45, 123]);
        assert_eq!(parse_lsof_pids(""), Vec::<i32>::new());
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
    fn a_long_command_is_cut_for_display() {
        let long = "x".repeat(SHOWN_COMMAND + 5);
        assert_eq!(shown(&long).chars().count(), SHOWN_COMMAND + 1);
        assert_eq!(shown("cargo build"), "cargo build");
    }

    #[test]
    fn a_blocked_report_exists_only_while_the_lock_is_held() {
        let (_fixture, path) = lock_file("report");
        assert!(blocked_report(&path, Duration::from_secs(60)).is_none());
        let exclusive = OpenOptions::new().read(true).open(&path).expect("open");
        assert!(flock_nonblocking(&exclusive).expect("exclusive"));
        let report = blocked_report(&path, Duration::from_secs(60)).expect("held");
        assert!(report.contains("held exclusively"), "{report}");
        assert!(report.contains("no other slot was tried"), "{report}");
        drop(exclusive);
    }
}
