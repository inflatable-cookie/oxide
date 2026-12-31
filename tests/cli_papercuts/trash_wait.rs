//! oxide#390 & oxide#438: eviction cleanup never blocks command exit.
//!
//! When an admission evicts an idle slot over the pool's budget, the decision
//! is committed durably to `oxide-managed/idle-evictions.json` under the pool
//! lock and handed off to a detached `__oxide-settle-trash` worker. The
//! evicting command releases its slot and host permit and exits immediately
//! without waiting on trash deletion. If the detached worker crashes mid-pass,
//! the durable record stays and the next command resumes and finishes it.

use super::{private_env, Scratch, OXIDE};
use serde_json::Value;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

struct Fixture {
    scratch: Scratch,
    bin: PathBuf,
    hold: PathBuf,
    worker_pid: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let scratch = Scratch::new("cli-papercuts");
        let bin = scratch.path().join("bin");
        fs::create_dir_all(&bin).unwrap();
        let cargo = bin.join("cargo");
        // `BIG` leaves the slot over the 2 MiB pool budget, so the next
        // admission of another project evicts it.
        fs::write(
            &cargo,
            r#"#!/bin/sh
case "$1" in
  locate-project) echo "$PWD/Cargo.toml" ;;
  check)
    if [ -n "${BIG:-}" ]; then
      head -c 4194304 /dev/zero > "$CARGO_BUILD_BUILD_DIR/big"
    fi ;;
esac
"#,
        )
        .unwrap();
        fs::set_permissions(&cargo, fs::Permissions::from_mode(0o755)).unwrap();
        let hold = scratch.path().join("hold");
        fs::write(&hold, "").unwrap();
        let worker_pid = scratch.path().join("trash-worker.pid");
        Self {
            scratch,
            bin,
            hold,
            worker_pid,
        }
    }

    fn checkout(&self, name: &str) -> PathBuf {
        let path = self.scratch.path().join(name);
        fs::create_dir_all(&path).unwrap();
        fs::write(
            path.join("Cargo.toml"),
            format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n"),
        )
        .unwrap();
        path
    }

    fn command(&self, checkout: &Path) -> Command {
        let pool = self.scratch.path().join("pool");
        let mut command = private_env(self.scratch.path(), &self.bin, &pool);
        command
            .current_dir(checkout)
            .env("OXIDE_TASK_SCRATCH_ROOT", self.scratch.path())
            .env("OXIDE_POOL_CREATE", "1")
            .env("OXIDE_MAX_ACTIVE", "1")
            .stdin(Stdio::null());
        command
    }

    /// Build the slot the next admission will evict.
    fn build_the_victim(&self) {
        let victim = self.checkout("victim");
        let output = self
            .command(&victim)
            .env("BIG", "1")
            .arg("check")
            .output()
            .unwrap();
        success(&output);
    }

    /// Run the command whose admission evicts the victim, with the detached
    /// trash worker held on `self.hold`, and return `(elapsed, stderr)`.
    fn run_held_evictor(&self) -> (Duration, String) {
        let checkout = self.checkout("evictor");
        let started = Instant::now();
        let output = self
            .command(&checkout)
            .env("OXIDE_TEST_TRASH_HOLD", &self.hold)
            .env("OXIDE_TEST_TRASH_WORKER_PID", &self.worker_pid)
            .arg("check")
            .output()
            .unwrap();
        let elapsed = started.elapsed();
        success(&output);
        (
            elapsed,
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    }

    /// Another project's command at the host limit of one.
    fn next_command(&self) -> String {
        let checkout = self.checkout("next");
        let output = self
            .command(&checkout)
            .env("OXIDE_POOL_CAP", "1TiB")
            .env("OXIDE_TIMING", "1")
            .args(["check", "--admission-budget", "30s"])
            .output()
            .unwrap();
        success(&output);
        String::from_utf8_lossy(&output.stderr).into_owned()
    }

    /// The paths of the evictions the pool still has to settle.
    fn pending_evictions(&self) -> Vec<PathBuf> {
        let records = self
            .scratch
            .path()
            .join("pool/oxide-managed/idle-evictions.json");
        let Ok(bytes) = fs::read(records) else {
            return Vec::new();
        };
        let document: Value = serde_json::from_slice(&bytes).unwrap();
        document["records"]
            .as_array()
            .unwrap()
            .iter()
            .map(|record| PathBuf::from(record["path"].as_str().unwrap()))
            .collect()
    }

    fn wait_for_worker_pid(&self) -> i32 {
        let until = Instant::now() + Duration::from_secs(30);
        loop {
            if let Ok(text) = fs::read_to_string(&self.worker_pid) {
                if let Ok(pid) = text.trim().parse::<i32>() {
                    return pid;
                }
            }
            assert!(
                Instant::now() < until,
                "detached trash worker never recorded its PID at {}",
                self.worker_pid.display()
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn wait_until_settled(&self, victim_path: &Path) {
        let until = Instant::now() + Duration::from_secs(30);
        while !self.pending_evictions().is_empty() || victim_path.exists() {
            assert!(
                Instant::now() < until,
                "evicted slot trash did not settle: pending={:?}, exists={}",
                self.pending_evictions(),
                victim_path.exists()
            );
            thread::sleep(Duration::from_millis(25));
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        // Always release the hold file so no detached test worker lingers.
        let _ = fs::remove_file(&self.hold);
    }
}

fn success(output: &Output) {
    assert!(
        output.status.success(),
        "{:?}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
}

fn host_limit_ms(stderr: &str) -> f64 {
    let line = stderr
        .lines()
        .find_map(|line| line.strip_prefix("oxide: timing "))
        .unwrap_or_else(|| panic!("no timing line: {stderr}"));
    let timing: Value = serde_json::from_str(line).unwrap();
    timing["phases_ms"]["host_limit"].as_f64().unwrap()
}

/// Regression (oxide#438): command exit never waits on an evicted slot's trash
/// deletion. The evicting command finishes promptly while the detached worker
/// is still held, another command is never blocked by the host limit, and
/// releasing the hold lets the detached worker complete the deletion.
#[test]
fn command_exit_never_waits_for_an_evicted_slots_trash_and_detached_worker_finishes_it() {
    let fixture = Fixture::new();
    fixture.build_the_victim();

    let (elapsed, stderr) = fixture.run_held_evictor();
    let eviction = stderr
        .lines()
        .find(|line| line.contains("evicted idle slot 1 for the pool byte budget"))
        .unwrap_or_else(|| panic!("missing byte-budget eviction notice: {stderr}"));
    assert!(eviction.contains("recorded "), "{eviction}");
    assert!(
        eviction.contains("estimated 0 bytes, budget 2097152 bytes"),
        "{eviction}"
    );
    assert!(
        elapsed < Duration::from_secs(10),
        "evicting command waited {elapsed:?} for trash deletion: {stderr}"
    );
    assert!(
        !stderr.contains("only this command is waiting for it"),
        "evicting command should not block waiting on trash: {stderr}"
    );
    let _worker_pid = fixture.wait_for_worker_pid();
    let pending = fixture.pending_evictions();
    assert_eq!(pending.len(), 1, "{pending:?}");
    assert!(pending[0].is_dir(), "the deletion is still outstanding");

    let next = fixture.next_command();
    assert_eq!(host_limit_ms(&next), 0.0, "{next}");

    fs::remove_file(&fixture.hold).unwrap();
    fixture.wait_until_settled(&pending[0]);
}

/// Regression (oxide#438): killing the detached trash worker mid-handoff
/// (`SIGKILL`) leaves the durable eviction record and victim intact, releases
/// the per-pool worker lock, and the next `oxide` command resumes and finishes
/// the deletion.
#[test]
#[allow(
    unsafe_code,
    reason = "Calls libc kill to simulate detached worker crash"
)]
fn a_crash_during_handed_off_trash_deletion_is_resumed_by_the_next_command() {
    let fixture = Fixture::new();
    fixture.build_the_victim();

    let (elapsed, stderr) = fixture.run_held_evictor();
    assert!(
        elapsed < Duration::from_secs(10),
        "evicting command waited {elapsed:?}: {stderr}"
    );
    let worker_pid = fixture.wait_for_worker_pid();
    let pending = fixture.pending_evictions();
    assert_eq!(pending.len(), 1, "{pending:?}");
    assert!(pending[0].is_dir(), "the deletion is still outstanding");

    // Crash the detached worker with SIGKILL while it is held before settle.
    // SAFETY: `worker_pid` is the detached worker we just spawned for this fixture.
    assert_eq!(unsafe { libc::kill(worker_pid, libc::SIGKILL) }, 0);
    let until = Instant::now() + Duration::from_secs(10);
    loop {
        // SAFETY: signal 0 probes whether the PID still exists.
        let alive = unsafe { libc::kill(worker_pid, 0) } == 0;
        if !alive {
            break;
        }
        assert!(
            Instant::now() < until,
            "killed worker {worker_pid} still alive"
        );
        thread::sleep(Duration::from_millis(20));
    }

    // Durable record and victim root both survived the worker crash.
    assert_eq!(fixture.pending_evictions(), pending);
    assert!(pending[0].is_dir());

    // Release the hold and run the next command: it resumes and completes the deletion.
    fs::remove_file(&fixture.hold).unwrap();
    let next = fixture.next_command();
    assert_eq!(host_limit_ms(&next), 0.0, "{next}");
    fixture.wait_until_settled(&pending[0]);
}

/// A nested build borrows the outer `exec`'s host permit. It releases its slot,
/// returns the borrowed permit, and exits promptly without waiting for trash.
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn a_nested_build_returns_its_borrowed_permit_and_does_not_wait_for_trash() {
    let fixture = Fixture::new();
    let outer = fixture.checkout("outer");
    let evicting = fixture.checkout("evictor");
    let log = fixture.scratch.path().join("evictor.log");
    let done = fixture.scratch.path().join("nested-done");
    let go = fixture.scratch.path().join("go");
    let ready = fixture.scratch.path().join("ready");
    let mut child = fixture
        .command(&outer)
        // The victim's completed 4 MiB artifact reaches the recorded cap.
        .env("OXIDE_POOL_CAP", "4MiB")
        .env("OXIDE", OXIDE.as_os_str())
        .env("HOLD", &fixture.hold)
        .env("PID_FILE", &fixture.worker_pid)
        .env("LOG", &log)
        .env("DONE", &done)
        .env("GO", &go)
        .env("READY", &ready)
        .env("EVICTING", &evicting)
        .args([
            "exec",
            "--",
            "/bin/sh",
            "-ec",
            r#": > "$READY"
while [ ! -f "$GO" ]; do sleep 0.02; done
cd "$EVICTING"
OXIDE_TEST_TRASH_HOLD="$HOLD" OXIDE_TEST_TRASH_WORKER_PID="$PID_FILE" "$OXIDE" check 2> "$LOG"
: > "$DONE""#,
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    fs::write(&log, "").unwrap();
    let until = Instant::now() + Duration::from_secs(60);
    while !ready.exists() {
        assert!(
            child.try_wait().unwrap().is_none() && Instant::now() < until,
            "the outer tool never started"
        );
        thread::sleep(Duration::from_millis(25));
    }
    fixture.build_the_victim();
    fs::write(&go, "").unwrap();

    // The nested build AND outer exec both finish promptly while trash is held.
    let until = Instant::now() + Duration::from_secs(20);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        assert!(
            Instant::now() < until,
            "nested build blocked waiting on trash: {}",
            fs::read_to_string(&log).unwrap_or_default()
        );
        thread::sleep(Duration::from_millis(25));
    };
    assert!(status.success(), "{status:?}");
    assert!(done.exists(), "nested command completed");
    let nested_log = fs::read_to_string(&log).unwrap();
    assert!(
        nested_log.contains("oxide: quick · slot "),
        "the nested build ran: {nested_log}"
    );
    let _worker_pid = fixture.wait_for_worker_pid();
    let pending = fixture.pending_evictions();
    assert_eq!(pending.len(), 1, "{pending:?}");

    let next = fixture.next_command();
    assert_eq!(host_limit_ms(&next), 0.0, "{next}");

    fs::remove_file(&fixture.hold).unwrap();
    fixture.wait_until_settled(&pending[0]);
}
