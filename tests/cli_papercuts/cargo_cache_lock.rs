//! oxide#521: pre-lease wait on a held Cargo package-cache lock and recovery wording.

use super::test_outputs::{oxide_command, oxide_in, summary_slot, warm_reuse_app};
use super::{fake_cargo, private_env, Scratch};
use serde_json::Value;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

struct LockHolder(Child);

impl Drop for LockHolder {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn hold_package_cache_exclusively(cargo_home: &Path) -> (LockHolder, PathBuf, u32) {
    fs::create_dir_all(cargo_home).unwrap();
    let lock = cargo_home.join(".package-cache");
    fs::write(&lock, b"").unwrap();
    let ready = cargo_home.join("holder-ready");
    let _ = fs::remove_file(&ready);
    let child = Command::new("python3")
        .args([
            "-c",
            "import fcntl,sys,time; f=open(sys.argv[1],'r+'); \
             fcntl.flock(f, fcntl.LOCK_EX); \
             open(sys.argv[2],'w').write('x'); time.sleep(60)",
        ])
        .arg(&lock)
        .arg(&ready)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn package-cache lock holder");
    let limit = Instant::now() + Duration::from_secs(10);
    while !ready.exists() {
        assert!(
            Instant::now() < limit,
            "holder never acquired .package-cache"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let pid = child.id();
    (LockHolder(child), lock, pid)
}

fn create_project(scratch: &Path) -> PathBuf {
    let app = scratch.join("app");
    fs::create_dir_all(app.join("src")).unwrap();
    fs::write(
        app.join("Cargo.toml"),
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(app.join("src/lib.rs"), "pub fn ok() {}\n").unwrap();
    app
}

fn pool_slot_count(scratch: &Path, bin: &Path, pool: &Path, app: &Path) -> usize {
    let output = private_env(scratch, bin, pool)
        .current_dir(app)
        .env("OXIDE_TASK_SCRATCH_ROOT", scratch)
        .env("OXIDE_POOL_CREATE", "1")
        .args(["status", "--json"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let status: Value = serde_json::from_slice(&output.stdout).unwrap();
    status["internal"]["slots"].as_array().unwrap().len()
}

fn assert_recovery_wording(text: &str) {
    assert!(text.contains("stop your own stuck holder"), "{text}");
    assert!(text.contains("never delete/edit .package-cache"), "{text}");
    assert!(text.contains("--offline"), "{text}");
    assert!(text.contains("CARGO_HOME"), "{text}");
}

#[test]
fn pre_lease_wait_leases_no_slot_until_package_cache_lock_releases() {
    let scratch = Scratch::new("cli-papercuts");
    let root = scratch.path();
    let app = create_project(root);
    let (bin, log) = fake_cargo(root, &app.join("Cargo.toml"));
    let pool = root.join("pool");
    let cargo_home = root.join("cargo-home");

    let (holder, lock, holder_pid) = hold_package_cache_exclusively(&cargo_home);

    let wait_log = root.join("wait.stderr");
    let mut command = private_env(root, &bin, &pool)
        .current_dir(&app)
        .env("OXIDE_TASK_SCRATCH_ROOT", root)
        .env("OXIDE_POOL_CREATE", "1")
        .arg("check")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::from(fs::File::create(&wait_log).unwrap()))
        .spawn()
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(20);
    let announced = loop {
        let stderr = fs::read_to_string(&wait_log).unwrap_or_default();
        if stderr.contains("waiting before leasing a slot") {
            break stderr;
        }
        assert!(
            command.try_wait().unwrap().is_none(),
            "oxide exited while package-cache lock was held: {stderr}"
        );
        assert!(
            Instant::now() < deadline,
            "oxide never announced the pre-lease package-cache wait: {stderr}"
        );
        std::thread::sleep(Duration::from_millis(20));
    };

    assert!(
        announced.contains(&lock.display().to_string()),
        "{announced}"
    );
    assert!(
        announced.contains(&format!("open by pid {holder_pid} ")),
        "{announced}"
    );
    assert!(announced.contains("waited "), "{announced}");
    assert!(!announced.contains("oxide: waiting for "), "{announced}");
    assert_recovery_wording(&announced);

    // No slot is leased while the package-cache lock is held, and fake cargo
    // `check` has not started yet.
    assert_eq!(pool_slot_count(root, &bin, &pool, &app), 0);
    let cargo_calls = fs::read_to_string(&log).unwrap_or_default();
    assert!(
        !cargo_calls.lines().any(|line| line.starts_with("check")),
        "cargo check ran while package-cache lock was held: {cargo_calls}"
    );

    // Release the lock and confirm the command proceeds to lease a slot and succeed.
    drop(holder);
    let output = command.wait_with_output().unwrap();
    let final_stderr = fs::read_to_string(&wait_log).unwrap();
    assert!(output.status.success(), "{final_stderr}");
    assert!(final_stderr.contains("is free (waited "), "{final_stderr}");
    assert_eq!(pool_slot_count(root, &bin, &pool, &app), 1);
    let cargo_calls = fs::read_to_string(&log).unwrap();
    assert!(
        cargo_calls.lines().any(|line| line.starts_with("check")),
        "expected cargo check after lock release: {cargo_calls}"
    );
}

#[test]
#[allow(
    unsafe_code,
    reason = "Opens a nonblocking pipe for --budget-events across exec"
)]
fn pre_lease_wait_budget_timeout_fails_with_holder_report_without_leasing() {
    use std::io::Read;
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt;

    let scratch = Scratch::new("cli-papercuts");
    let root = scratch.path();
    let app = create_project(root);
    let (bin, log) = fake_cargo(root, &app.join("Cargo.toml"));
    let pool = root.join("pool");
    let cargo_home = root.join("cargo-home");

    // Create the pool and its first slot outside the budgeted command
    // (oxide#557): pool creation and first-run preparation count against the
    // admission budget, and on a slow or loaded machine they can consume it
    // before the pre-lease wait starts, which ends with the generic budget
    // stop instead of the holder report under test.
    let warm = private_env(root, &bin, &pool)
        .current_dir(&app)
        .env("OXIDE_TASK_SCRATCH_ROOT", root)
        .env("OXIDE_POOL_CREATE", "1")
        .arg("check")
        .output()
        .unwrap();
    assert!(
        warm.status.success(),
        "{}",
        String::from_utf8_lossy(&warm.stderr)
    );
    assert_eq!(pool_slot_count(root, &bin, &pool, &app), 1);
    let cargo_before = fs::read_to_string(&log).unwrap();

    let (_holder, lock, holder_pid) = hold_package_cache_exclusively(&cargo_home);

    let (mut reader, writer) = std::io::pipe().unwrap();
    let fd = writer.as_raw_fd();
    // SAFETY: the pipe is new and this test owns the write descriptor.
    assert_eq!(
        unsafe { libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK) },
        0
    );

    // Warm preparation reaches the wait in about 0.5s locally (cold pool:
    // about 1.7s, against the 2s budget that failed on loaded runners). The
    // budget below leaves a wide margin over warm preparation, and the poll
    // for the wait announcement proves the wait began before it expires.
    let wait_log = root.join("budget-wait.stderr");
    let mut command = private_env(root, &bin, &pool);
    command
        .current_dir(&app)
        .env("OXIDE_TASK_SCRATCH_ROOT", root)
        .env("OXIDE_POOL_CREATE", "1")
        .args(["check", "--admission-budget", "10s", "--budget-events"])
        .arg(fd.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::from(fs::File::create(&wait_log).unwrap()));
    // SAFETY: only fcntl is called in the child and `writer` stays alive until spawn.
    unsafe {
        command.pre_exec(move || {
            if libc::fcntl(writer.as_raw_fd(), libc::F_SETFD, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command.spawn().unwrap();
    drop(command);

    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let stderr = fs::read_to_string(&wait_log).unwrap_or_default();
        if stderr.contains("waiting before leasing a slot") {
            break;
        }
        assert!(
            child.try_wait().unwrap().is_none(),
            "oxide exited before the pre-lease wait began: {stderr}"
        );
        assert!(
            Instant::now() < deadline,
            "oxide never announced the pre-lease wait: {stderr}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    let output = child.wait_with_output().unwrap();

    let mut events = String::new();
    reader.read_to_string(&mut events).unwrap();
    let stderr = fs::read_to_string(&wait_log).unwrap();
    assert_eq!(output.status.code(), Some(124), "{stderr}");
    assert!(stderr.contains(&lock.display().to_string()), "{stderr}");
    assert!(stderr.contains("stayed held exclusively"), "{stderr}");
    assert!(
        stderr.contains(&format!("open by pid {holder_pid} ")),
        "{stderr}"
    );
    assert!(stderr.contains("without leasing a slot"), "{stderr}");
    assert!(
        stderr.contains("stopped by the admission budget"),
        "{stderr}"
    );
    assert_recovery_wording(&stderr);

    let finished: Value = events
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find(|event| event["event"] == "finished")
        .unwrap_or_else(|| panic!("expected finished budget event, got {events:?}"));
    assert_eq!(finished["outcome"], "admission_deadline", "{finished}");
    assert_eq!(finished["stop_origin"], "admission", "{finished}");
    assert_eq!(finished["lease"], "released", "{finished}");
    assert_eq!(finished["exit_code"], 124, "{finished}");

    // The budgeted command leased no slot (the warm-up slot is still the
    // only one) and ran no cargo check beyond the warm-up's.
    assert_eq!(pool_slot_count(root, &bin, &pool, &app), 1);
    let cargo_calls = fs::read_to_string(&log).unwrap_or_default();
    let checks = |text: &str| {
        text.lines()
            .filter(|line| line.starts_with("check"))
            .count()
    };
    assert_eq!(
        checks(&cargo_calls),
        checks(&cargo_before),
        "cargo check should not run after budget timeout: {cargo_calls}"
    );
}

#[test]
fn status_reports_package_cache_holder_and_recovery_guidance() {
    let scratch = Scratch::new("cli-papercuts");
    let root = scratch.path();
    let app = create_project(root);
    let (bin, _) = fake_cargo(root, &app.join("Cargo.toml"));
    let pool = root.join("pool");
    let cargo_home = root.join("cargo-home");

    let (holder, lock, holder_pid) = hold_package_cache_exclusively(&cargo_home);

    let held = private_env(root, &bin, &pool)
        .current_dir(&app)
        .env("OXIDE_TASK_SCRATCH_ROOT", root)
        .arg("status")
        .output()
        .unwrap();
    assert!(
        held.status.success(),
        "{}",
        String::from_utf8_lossy(&held.stderr)
    );
    let stdout = String::from_utf8_lossy(&held.stdout);
    assert!(
        stdout.contains(&format!(
            "package cache lock: held exclusively ({})",
            lock.display()
        )),
        "{stdout}"
    );
    assert!(
        stdout.contains(&format!("open by pid {holder_pid} ")),
        "{stdout}"
    );
    assert_recovery_wording(&stdout);

    drop(holder);
    let free = private_env(root, &bin, &pool)
        .current_dir(&app)
        .env("OXIDE_TASK_SCRATCH_ROOT", root)
        .arg("status")
        .output()
        .unwrap();
    assert!(free.status.success());
    let stdout = String::from_utf8_lossy(&free.stdout);
    assert!(
        stdout.contains(&format!("package cache lock: free ({})", lock.display())),
        "{stdout}"
    );
}

/// A second checkout of a committed app whose build left one idle slot, and a
/// Cargo wrapper that lets another process take the package-cache lock just
/// before the freshness probe's `cargo metadata`: after the slot is leased.
/// The holder writes its pid to `holder-pid` and exits when `release` exists.
fn late_holder_fixture(root: &Path) -> (PathBuf, String) {
    let app = warm_reuse_app(root);
    fs::write(app.join(".gitignore"), "/target\n").unwrap();
    let second = root.join("second");
    for args in [
        &["init", "-q"][..],
        &["add", "."],
        &["commit", "-qm", "fixture"],
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            second.to_str().unwrap(),
        ],
    ] {
        let output = Command::new("git")
            .current_dir(&app)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(["-c", "user.name=fixture"])
            .args(["-c", "user.email=fixture@example.invalid"])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
    }
    let (_, first) = oxide_in(root, &app, &["check"]);

    let real = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|dir| dir.join("cargo"))
        .find(|path| path.is_file())
        .expect("cargo on PATH");
    fs::write(
        root.join("hold.py"),
        "import fcntl,os,sys,time\n\
         root=sys.argv[1]\n\
         f=open(root+'/cargo-home/.package-cache','a+')\n\
         fcntl.flock(f, fcntl.LOCK_EX)\n\
         open(root+'/pid.tmp','w').write(str(os.getpid()))\n\
         os.rename(root+'/pid.tmp', root+'/holder-pid')\n\
         end=time.time()+90\n\
         while time.time()<end and not os.path.exists(root+'/release'): time.sleep(.02)\n",
    )
    .unwrap();
    let bin = root.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let wrapper = bin.join("cargo");
    // The holder leads its own session, so it is not part of the probe's group,
    // and closes what it inherited: the slot's hold passes to every descendant.
    fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nif [ \"$1\" = metadata ] && [ ! -e '{root}/armed' ]; then\n\
             : > '{root}/armed'\n\
             python3 -c 'import os,sys; os.fork() and os._exit(0); os.setsid(); os.closerange(3, 256); os.execvp(\"python3\", [\"python3\"]+sys.argv[1:])' '{root}/hold.py' '{root}' </dev/null >/dev/null 2>&1\n\
             while [ ! -e '{root}/holder-pid' ]; do sleep 0.02; done\nfi\n\
             exec '{real}' \"$@\"\n",
            root = root.display(),
            real = real.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
    (second, summary_slot(&first).to_owned())
}

/// Ends the late holder even when the test fails.
struct Release(PathBuf);

impl Drop for Release {
    fn drop(&mut self) {
        let _ = fs::write(self.0.join("release"), "");
    }
}

fn wait_for_text(child: &mut Child, log: &Path, text: &str) -> String {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let stderr = fs::read_to_string(log).unwrap_or_default();
        if stderr.contains(text) {
            return stderr;
        }
        assert!(
            child.try_wait().unwrap().is_none(),
            "oxide exited before `{text}`: {stderr}"
        );
        assert!(Instant::now() < deadline, "never saw `{text}`: {stderr}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn idle_slots(root: &Path, app: &Path) -> Vec<bool> {
    let output = oxide_command(root, app)
        .args(["status", "--json"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let status: Value = serde_json::from_slice(&output.stdout).unwrap();
    status["internal"]["slots"]
        .as_array()
        .unwrap()
        .iter()
        .map(|slot| slot["state"] == "idle")
        .collect()
}

/// A process takes the lock after the slot was leased and keeps it. The
/// command gives the slot back, waits without one, then leases the same warm
/// slot again and passes the freshness gate.
#[test]
fn a_late_long_holder_makes_the_command_give_its_slot_back() {
    let scratch = Scratch::new("late-cache-holder");
    let root = scratch.path();
    let (second, slot) = late_holder_fixture(root);
    let release = Release(root.to_path_buf());
    let log = root.join("late.stderr");
    let mut child = oxide_command(root, &second)
        .args(["check", "--offline"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(fs::File::create(&log).unwrap()))
        .spawn()
        .unwrap();
    let waiting = wait_for_text(&mut child, &log, "waiting before leasing a slot");
    let holder = fs::read_to_string(root.join("holder-pid")).unwrap();
    assert!(
        waiting.contains(&format!("open by pid {holder} ")),
        "{waiting}"
    );
    assert!(
        waiting.contains("the freshness check is waiting"),
        "{waiting}"
    );
    // One wait: the second part goes on from the probe's seconds.
    assert!(
        !waiting.contains("waiting before leasing a slot (waited 0 s)"),
        "{waiting}"
    );
    assert_eq!(
        idle_slots(root, &second),
        [true],
        "the slot was not returned"
    );
    drop(release);
    assert!(child.wait().unwrap().success());
    let stderr = fs::read_to_string(&log).unwrap();
    assert_eq!(summary_slot(&stderr), slot, "{stderr}");
    assert!(stderr.contains("from another checkout's build"), "{stderr}");
    assert!(
        !stderr.contains("refused another checkout's slot"),
        "{stderr}"
    );
    assert_eq!(idle_slots(root, &second), [true]);
}

/// An admission deadline that ends the wait inside the probe, and a signal
/// that ends it there, both stop the command on time and leak no lease.
#[test]
#[allow(unsafe_code, reason = "Signals the oxide process this test started")]
fn a_deadline_or_signal_ends_a_wait_that_began_in_the_slot() {
    for budgeted in [true, false] {
        let scratch = Scratch::new("late-cache-holder-stop");
        let root = scratch.path();
        let (second, _) = late_holder_fixture(root);
        let _release = Release(root.to_path_buf());
        let log = root.join("late.stderr");
        let mut command = oxide_command(root, &second);
        command.arg("check");
        if budgeted {
            // The fixture is already warm; 10s leaves preparation and the
            // probe's start a wide margin (oxide#557). The poll below proves
            // the wait began before the deadline ends it.
            command.args(["--admission-budget", "10s"]);
        }
        command.arg("--offline");
        let started = Instant::now();
        let mut child = command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(fs::File::create(&log).unwrap()))
            .spawn()
            .unwrap();
        let expected = if budgeted {
            wait_for_text(&mut child, &log, "the freshness check is waiting");
            124
        } else {
            wait_for_text(&mut child, &log, "the freshness check is waiting");
            // SAFETY: the child is running and has not been reaped.
            assert_eq!(
                unsafe { libc::kill(i32::try_from(child.id()).unwrap(), libc::SIGTERM) },
                0
            );
            128 + libc::SIGTERM
        };
        let stopping = Instant::now();
        let status = child.wait().unwrap();
        let stderr = fs::read_to_string(&log).unwrap();
        assert_eq!(status.code(), Some(expected), "{stderr}");
        if budgeted {
            assert!(started.elapsed() < Duration::from_secs(20), "{stderr}");
            assert!(stderr.contains("the admission deadline passed"), "{stderr}");
        } else {
            assert!(stopping.elapsed() < Duration::from_secs(10), "{stderr}");
        }
        assert_eq!(idle_slots(root, &second), [true], "{stderr}");
    }
}

/// The same late holder when `lsof` finds nothing: the probe may be waiting or
/// holding the lock itself, so it keeps the slot and waits the holder out.
#[test]
fn a_late_holder_without_lsof_is_waited_out_in_the_slot() {
    let scratch = Scratch::new("late-cache-holder-blind");
    let root = scratch.path();
    let (second, slot) = late_holder_fixture(root);
    let release = Release(root.to_path_buf());
    let lsof = root.join("bin/lsof");
    fs::write(&lsof, "#!/bin/sh\nexit 1\n").unwrap();
    fs::set_permissions(&lsof, fs::Permissions::from_mode(0o755)).unwrap();
    let log = root.join("late.stderr");
    let mut child = oxide_command(root, &second)
        .args(["check", "--offline"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(fs::File::create(&log).unwrap()))
        .spawn()
        .unwrap();
    let limit = Instant::now() + Duration::from_secs(60);
    while !root.join("holder-pid").exists() {
        assert!(Instant::now() < limit, "the late holder never arrived");
        std::thread::sleep(Duration::from_millis(20));
    }
    // Longer than a seen wait keeps the slot.
    std::thread::sleep(Duration::from_secs(7));
    assert!(child.try_wait().unwrap().is_none());
    assert_eq!(idle_slots(root, &second), [false], "the slot was returned");
    drop(release);
    assert!(child.wait().unwrap().success());
    let stderr = fs::read_to_string(&log).unwrap();
    assert_eq!(summary_slot(&stderr), slot, "{stderr}");
    assert!(stderr.contains("from another checkout's build"), "{stderr}");
}
