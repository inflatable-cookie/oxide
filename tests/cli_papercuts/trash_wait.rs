//! oxide#390: a command waits for an evicted slot's trash only after it has
//! released its own slot and host permit, with a recording fake `cargo`, a
//! private pool and a host limit of one.
//!
//! The evicted slot is over the pool's budget. A debug-build control keeps the
//! evicting command's settle pass waiting while a file exists, which stands for
//! a deletion that takes long, however fast the disk is.

use super::{private_env, Scratch, OXIDE};
use serde_json::Value;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

/// The progress line a command prints once it has waited a while for trash.
const WAITING: &str = "only this command is waiting for it";

struct Fixture {
    scratch: Scratch,
    bin: PathBuf,
    hold: PathBuf,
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
        Self { scratch, bin, hold }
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

    /// Start the command whose admission evicts the victim, with its deletion
    /// held, and return once it is waiting for that trash.
    fn start_the_evictor(&self) -> Evictor {
        let checkout = self.checkout("evictor");
        let log = self.scratch.path().join("evictor.log");
        let child = self
            .command(&checkout)
            .env("OXIDE_TEST_TRASH_HOLD", &self.hold)
            .arg("check")
            .stdout(Stdio::null())
            .stderr(fs::File::create(&log).unwrap())
            .spawn()
            .unwrap();
        let mut evictor = Evictor {
            child,
            log,
            hold: self.hold.clone(),
        };
        evictor.wait_until_waiting();
        evictor
    }

    /// Another project's command at the host limit of one. The admission
    /// budget ends the wait if a held permit blocks it. Its pool budget has
    /// room beside any slot still held, so only the host limit could stop it.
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
}

/// The evicting command. Dropping it lets its settle pass go and reaps it, so
/// a failing assertion leaves no process behind.
struct Evictor {
    child: Child,
    log: PathBuf,
    hold: PathBuf,
}

impl Evictor {
    fn log(&self) -> String {
        fs::read_to_string(&self.log).unwrap()
    }

    fn wait_until_waiting(&mut self) {
        let until = Instant::now() + Duration::from_secs(60);
        while !self.log().contains(WAITING) {
            assert!(
                self.child.try_wait().unwrap().is_none() && Instant::now() < until,
                "the evicting command never waited for its trash: {}",
                self.log()
            );
            thread::sleep(Duration::from_millis(50));
        }
    }

    fn is_running(&mut self) -> bool {
        self.child.try_wait().unwrap().is_none()
    }

    fn wait(&mut self) -> std::process::ExitStatus {
        let until = Instant::now() + Duration::from_secs(60);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            assert!(Instant::now() < until, "{}", self.log());
            thread::sleep(Duration::from_millis(25));
        }
    }
}

impl Drop for Evictor {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.hold);
        let _ = self.child.kill();
        let _ = self.child.wait();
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

/// Counterfactual: the wait ran before the release, so the next command sat on
/// the host limit until the deletion ended and its admission budget expired.
#[test]
fn the_next_command_never_waits_for_an_evicted_slots_trash() {
    let fixture = Fixture::new();
    fixture.build_the_victim();
    let mut evictor = fixture.start_the_evictor();
    let pending = fixture.pending_evictions();
    assert_eq!(pending.len(), 1, "{pending:?}");
    assert!(pending[0].is_dir(), "the deletion is still outstanding");

    let next = fixture.next_command();
    assert_eq!(host_limit_ms(&next), 0.0, "{next}");
    assert!(
        evictor.is_running(),
        "the evicting command still waits for its trash: {}",
        evictor.log()
    );

    fs::remove_file(&fixture.hold).unwrap();
    assert!(evictor.wait().success(), "{}", evictor.log());
    assert_eq!(fixture.pending_evictions(), [] as [std::path::PathBuf; 0]);
    assert!(!pending[0].exists());
}

#[test]
#[allow(unsafe_code, reason = "Calls libc kill")]
fn a_signal_or_crash_during_the_trash_wait_leaves_the_record_for_the_next_command() {
    for signal in [libc::SIGTERM, libc::SIGKILL] {
        let fixture = Fixture::new();
        fixture.build_the_victim();
        let mut evictor = fixture.start_the_evictor();
        let pid = i32::try_from(evictor.child.id()).unwrap();
        // SAFETY: the child is unreaped, so its PID still names it.
        assert_eq!(unsafe { libc::kill(pid, signal) }, 0);
        let status = evictor.wait();
        if signal == libc::SIGTERM {
            // The command's own child had succeeded.
            assert!(status.success(), "{status:?}: {}", evictor.log());
            assert!(
                evictor
                    .log()
                    .contains("the signal ends this command, its durable record stays"),
                "{}",
                evictor.log()
            );
        } else {
            assert_eq!(status.signal(), Some(libc::SIGKILL));
        }
        let pending = fixture.pending_evictions();
        assert_eq!(pending.len(), 1, "{signal}: {pending:?}");
        assert!(pending[0].is_dir(), "{signal}");

        // The slot was released before the wait, so nothing holds the next
        // command, and it finishes the deletion.
        let next = fixture.next_command();
        assert_eq!(host_limit_ms(&next), 0.0, "{signal}: {next}");
        assert!(fixture.pending_evictions().is_empty(), "{signal}: {next}");
        assert!(!pending[0].exists(), "{signal}: {next}");
    }
}

/// A nested build borrows the outer `exec`'s host permit. It returns the permit
/// once its slot is released, before it waits for trash.
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn a_nested_build_returns_its_borrowed_permit_before_it_waits_for_trash() {
    let fixture = Fixture::new();
    let outer = fixture.checkout("outer");
    let evicting = fixture.checkout("evictor");
    let log = fixture.scratch.path().join("evictor.log");
    let go = fixture.scratch.path().join("go");
    let ready = fixture.scratch.path().join("ready");
    // The nested build inherits this budget. The held outer slot is charged
    // like the largest measured one, so the budget leaves room beside it once
    // the victim goes, and not before.
    let child = fixture
        .command(&outer)
        .env("OXIDE_POOL_CAP", "6MiB")
        .env("OXIDE", OXIDE)
        .env("HOLD", &fixture.hold)
        .env("LOG", &log)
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
OXIDE_TEST_TRASH_HOLD="$HOLD" "$OXIDE" check 2> "$LOG""#,
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    fs::write(&log, "").unwrap();
    let mut session = Evictor {
        child,
        log,
        hold: fixture.hold.clone(),
    };
    let until = Instant::now() + Duration::from_secs(60);
    while !ready.exists() {
        assert!(
            session.is_running() && Instant::now() < until,
            "the outer tool never started"
        );
        thread::sleep(Duration::from_millis(25));
    }
    // The victim is built after the outer command's admission, so the nested
    // build's admission is the one that evicts it.
    fixture.build_the_victim();
    fs::write(&go, "").unwrap();
    session.wait_until_waiting();

    let next = fixture.next_command();
    assert_eq!(host_limit_ms(&next), 0.0, "{next}");
    assert!(session.is_running(), "{}", session.log());

    fs::remove_file(&fixture.hold).unwrap();
    assert!(session.wait().success(), "{}", session.log());
    assert!(
        session.log().contains("quick profile"),
        "the nested build ran: {}",
        session.log()
    );
    assert_eq!(fixture.pending_evictions(), [] as [std::path::PathBuf; 0]);
}
