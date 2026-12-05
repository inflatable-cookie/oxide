//! oxide#390: the opt-in `OXIDE_TIMING=1` line at the process boundary, with a
//! recording fake `cargo` and a private pool.

use super::{private_env, Scratch};
use serde_json::Value;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

/// A fake `cargo` whose `check` marks its start and sleeps for
/// `CHILD_SECONDS`.
fn sleeping_cargo(scratch: &Path) -> PathBuf {
    let bin = scratch.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let cargo = bin.join("cargo");
    fs::write(
        &cargo,
        "#!/bin/sh\ncase \"$1\" in\n  locate-project) echo \"$PWD/Cargo.toml\" ;;\n  check) : > started; sleep \"${CHILD_SECONDS:-0}\" ;;\nesac\n",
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
    let bin = sleeping_cargo(root);
    let (first, second) = (checkout(root, "first"), checkout(root, "second"));

    // Default output carries no timing line.
    let quiet = command(root, &bin, &first).arg("check").output().unwrap();
    assert!(!stderr(&quiet).contains("oxide: timing"));

    fs::remove_file(first.join("started")).unwrap();
    let holder = command(root, &bin, &first)
        .arg("check")
        .env("CHILD_SECONDS", "3")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    while !first.join("started").exists() {
        assert!(Instant::now() < deadline, "the first child did not start");
        std::thread::sleep(Duration::from_millis(20));
    }
    let waiter = command(root, &bin, &second)
        .args(["check", "--admission-budget", "60s"])
        .env("OXIDE_TIMING", "1")
        .output()
        .unwrap();
    stderr(&holder.wait_with_output().unwrap());
    let text = stderr(&waiter);
    let lines = timing_lines(&text);
    assert_eq!(lines.len(), 1, "{text}");
    let timing = &lines[0];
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
    let bin = sleeping_cargo(root);
    let first = checkout(root, "first");
    let output = command(root, &bin, &first)
        .args(["check", "--help"])
        .env("OXIDE_TIMING", "1")
        .output()
        .unwrap();
    assert!(!stderr(&output).contains("oxide: timing"));
}
