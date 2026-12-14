//! oxide#521: pre-lease wait on a held Cargo package-cache lock and recovery wording.

use super::{fake_cargo, private_env, Scratch};
use serde_json::Value;
use std::fs;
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

    let (_holder, lock, holder_pid) = hold_package_cache_exclusively(&cargo_home);

    let (mut reader, writer) = std::io::pipe().unwrap();
    let fd = writer.as_raw_fd();
    // SAFETY: the pipe is new and this test owns the write descriptor.
    assert_eq!(
        unsafe { libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK) },
        0
    );

    let mut command = private_env(root, &bin, &pool);
    command
        .current_dir(&app)
        .env("OXIDE_TASK_SCRATCH_ROOT", root)
        .env("OXIDE_POOL_CREATE", "1")
        .args(["check", "--admission-budget", "2s", "--budget-events"])
        .arg(fd.to_string())
        .stdin(Stdio::null());
    // SAFETY: only fcntl is called in the child and `writer` stays alive until spawn.
    unsafe {
        command.pre_exec(move || {
            if libc::fcntl(writer.as_raw_fd(), libc::F_SETFD, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let output = command.output().unwrap();
    drop(command);

    let mut events = String::new();
    reader.read_to_string(&mut events).unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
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

    // No slot was leased and cargo check never ran.
    assert_eq!(pool_slot_count(root, &bin, &pool, &app), 0);
    let cargo_calls = fs::read_to_string(&log).unwrap_or_default();
    assert!(
        !cargo_calls.lines().any(|line| line.starts_with("check")),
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
