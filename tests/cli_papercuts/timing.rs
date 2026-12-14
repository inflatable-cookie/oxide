//! oxide#390: the opt-in `OXIDE_TIMING=1` line at the process boundary, with a
//! recording fake `cargo` and a private pool.

use super::{private_env, Scratch};
use serde_json::Value;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

/// A fake `cargo` whose `check` marks its start. A command that sets
/// `HOLD_SLOT` holds its slot until that file exists, so the test decides when
/// the holder lets the waiter in.
fn fake_cargo(scratch: &Path) -> PathBuf {
    let bin = scratch.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let cargo = bin.join("cargo");
    fs::write(
        &cargo,
        "#!/bin/sh\ncase \"$1\" in\n  locate-project) echo \"$PWD/Cargo.toml\" ;;\n  check) : > started\n    # Not a timing assumption: the test writes $HOLD_SLOT as soon as the\n    # waiter announces its wait. The bound only keeps a broken handshake from\n    # hanging.\n    n=0\n    while [ -n \"${HOLD_SLOT:-}\" ] && [ ! -f \"$HOLD_SLOT\" ] && [ \"$n\" -lt 2400 ]; do\n      sleep 0.05\n      n=$((n + 1))\n    done ;;\nesac\n",
    )
    .unwrap();
    fs::set_permissions(&cargo, fs::Permissions::from_mode(0o755)).unwrap();
    bin
}

fn checkout(scratch: &Path, name: &str) -> PathBuf {
    let path = scratch.join(name);
    fs::create_dir_all(&path).unwrap();
    fs::write(
        path.join("Cargo.toml"),
        format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n"),
    )
    .unwrap();
    path
}

fn command(scratch: &Path, bin: &Path, checkout: &Path) -> Command {
    let mut command = private_env(scratch, bin, &scratch.join("pool"));
    command
        .current_dir(checkout)
        .env("OXIDE_POOL_CREATE", "1")
        .env("OXIDE_POOL_CAP", "64MiB")
        .env("OXIDE_MAX_ACTIVE", "1")
        .stdin(Stdio::null());
    command
}

fn stderr(output: &Output) -> String {
    let text = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(output.status.success(), "{text}");
    text
}

/// A command's stderr once it has exited, when the test redirected it to a file
/// to watch the wait it describes while the command still holds it.
fn stderr_file(output: &Output, path: &Path) -> String {
    let text = fs::read_to_string(path).unwrap();
    assert!(output.status.success(), "{text}");
    text
}

/// The wait a command announces when the host limit is in its way.
const HOST_LIMIT_WAIT: &str = "oxide: waiting for a build slot";

fn timing_lines(stderr: &str) -> Vec<Value> {
    stderr
        .lines()
        .filter_map(|line| line.strip_prefix("oxide: timing "))
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn timing_is_opt_in_and_partitions_the_wall_time_of_a_waiting_command() {
    let scratch = Scratch::new("cli-papercuts");
    let root = scratch.path();
    let bin = fake_cargo(root);
    let (first, second) = (checkout(root, "first"), checkout(root, "second"));

    // Default output carries no timing line.
    let quiet = command(root, &bin, &first).arg("check").output().unwrap();
    assert!(!stderr(&quiet).contains("oxide: timing"));

    // One holder holds the only slot until the waiter has announced that the
    // host limit is in its way. The handshake is the waiter's own announcement,
    // so the blocked attempt is guaranteed whatever the host's speed.
    let release = root.join("release");
    fs::remove_file(first.join("started")).unwrap();
    let holder = command(root, &bin, &first)
        .arg("check")
        .env("HOLD_SLOT", &release)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    while !first.join("started").exists() {
        assert!(Instant::now() < deadline, "the first child did not start");
        std::thread::sleep(Duration::from_millis(20));
    }
    // The waiter's stderr is a file, so this test can watch for the wait it
    // announces before it can be granted.
    let waiter_log = root.join("waiter.stderr");
    let mut waiter = command(root, &bin, &second)
        .args(["check", "--admission-budget", "300s"])
        .env("OXIDE_TIMING", "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::from(fs::File::create(&waiter_log).unwrap()))
        .spawn()
        .unwrap();
    let announced = || {
        fs::read_to_string(&waiter_log)
            .unwrap_or_default()
            .contains(HOST_LIMIT_WAIT)
    };
    let deadline = Instant::now() + Duration::from_secs(60);
    while !announced() {
        assert!(
            waiter.try_wait().unwrap().is_none(),
            "the waiter ended before it waited: {}",
            fs::read_to_string(&waiter_log).unwrap_or_default()
        );
        assert!(
            Instant::now() < deadline,
            "the waiter never announced its host-limit wait: {}",
            fs::read_to_string(&waiter_log).unwrap_or_default()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    fs::write(&release, "").unwrap();
    let output = waiter.wait_with_output().unwrap();
    stderr(&holder.wait_with_output().unwrap());
    let text = stderr_file(&output, &waiter_log);
    let lines = timing_lines(&text);
    assert_eq!(lines.len(), 1, "{text}");
    let timing = &lines[0];
    // The record names the build that produced it (oxide#523). Its version is
    // this package's; the pin is only present when the build was stamped.
    assert_eq!(timing["v"], 1, "{text}");
    assert_eq!(
        timing["build"]["version"],
        env!("CARGO_PKG_VERSION"),
        "{text}"
    );
    let pin = &timing["build"]["source_pin"];
    assert!(
        pin.is_null() || pin.as_str().is_some_and(|pin| pin.len() == 40),
        "{text}"
    );
    let phases = timing["phases_ms"].as_object().unwrap();
    let ms = |name: &str| phases[name].as_f64().unwrap();
    let wall = timing["wall_ms"].as_f64().unwrap();
    let sum: f64 = phases.values().map(|value| value.as_f64().unwrap()).sum();
    // Each figure is rounded to a microsecond.
    assert!((sum - wall).abs() < 0.1, "{sum} != {wall}: {text}");
    assert!(
        timing["attempts"]["blocked"].as_u64().unwrap() > 0,
        "{text}"
    );
    assert!(ms("child_setup") > 0.0 && ms("release") > 0.0, "{text}");
    let admission = &timing["admission"];
    let ns = |name: &str| admission[name].as_u64().unwrap();
    assert_eq!(
        ns("elapsed_ns"),
        ns("queue_ns") + ns("other_wait_ns") + ns("lock_wait_ns") + ns("work_ns")
    );
    assert!(
        admission["lock_holds"]["count"].as_u64().unwrap()
            < timing["admission_lock_holds"]["count"].as_u64().unwrap(),
        "post-child release adds to the whole-command holds only"
    );
    // `waited` is exactly the wait phases, to its printed tenth of a second.
    let reported_seconds: f64 = text
        .lines()
        .find_map(|line| line.strip_prefix("oxide: waited "))
        .and_then(|line| line.split_once("s "))
        .map_or_else(
            || panic!("no waited line: {text}"),
            |(seconds, _)| seconds.parse().unwrap(),
        );
    let wait_phases = (ms("queue") + ms("host_limit") + ms("other_wait")) / 1000.0;
    assert!(ms("host_limit") > 0.0, "{text}");
    assert!(
        (wait_phases - reported_seconds).abs() < 0.2,
        "{wait_phases} vs {reported_seconds}: {text}"
    );
}

#[test]
fn an_unleased_command_prints_no_timing() {
    let scratch = Scratch::new("cli-papercuts");
    let root = scratch.path();
    let bin = fake_cargo(root);
    let first = checkout(root, "first");
    let output = command(root, &bin, &first)
        .args(["check", "--help"])
        .env("OXIDE_TIMING", "1")
        .output()
        .unwrap();
    assert!(!stderr(&output).contains("oxide: timing"));
}
