use super::{fake_run_cargo, private_env, run_command, whole_target_fixture, Scratch};
use serde_json::Value;
use std::fs::{self, File};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

#[test]
fn converted_run_releases_the_same_slot_and_survives_a_rebuild() {
    let scratch = Scratch::new("run-outputs");
    let manifest = scratch.path().join("app/Cargo.toml");
    let (bin, _) = fake_run_cargo(scratch.path(), &manifest);
    let (checkout, pool, _) = whole_target_fixture(&scratch, &bin);
    let cargo = bin.join("cargo");
    fs::rename(&cargo, bin.join("recording-cargo")).unwrap();
    fs::write(
        &cargo,
        r#"#!/bin/sh
if [ "$1" = build ] && [ -n "$BUILD_DIR_LOG" ]; then
    printf '%s\n' "$CARGO_BUILD_BUILD_DIR" >> "$BUILD_DIR_LOG" || exit 1
fi
if [ "$1" = build ] && [ -n "$REBUILD_WITH" ]; then
    cat "$REBUILD_WITH" > "$FAKE_CARGO_PROGRAM" || exit 1
fi
exec "${0%/*}/recording-cargo" "$@"
"#,
    )
    .unwrap();
    fs::set_permissions(&cargo, fs::Permissions::from_mode(0o755)).unwrap();
    let published = checkout.join("target/debug/demo");
    let command = || {
        let mut command = run_command(&scratch, &bin, &pool, &manifest, &published);
        command
            .env("OXIDE_MAX_ACTIVE", "1")
            .env("OXIDE_COMPILER_CACHE", "off")
            .env("BUILD_DIR_LOG", scratch.path().join("build-dirs"))
            .env("RUN_READY", scratch.path().join("ready"));
        command
    };
    adopt_profile_outputs(&scratch, &bin, &pool, &checkout);
    let sibling = checkout.join("target/debug/helper");
    fs::write(&sibling, b"#!/bin/sh\nprintf 'sibling-first\\n'\n").unwrap();
    fs::set_permissions(&sibling, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(
        checkout.join("target/debug/libexample.so"),
        b"library-first",
    )
    .unwrap();
    let source = scratch.path().join("program.rs");
    fs::write(
        &source,
        r#"
use std::{env, fs, io::{self, Read}, path::PathBuf, process::{self, Command}};

fn main() {
    let mut args = env::args_os();
    let argv0 = args.next().unwrap();
    if args.next().unwrap() == "version" {
        println!("first");
        return;
    }
    let exe = env::current_exe().unwrap();
    let ready = PathBuf::from(env::var_os("RUN_READY").unwrap());
    let pending = ready.with_extension("pending");
    fs::write(&pending, format!("{}\n{}\n{}\n{}\n", exe.display(),
        PathBuf::from(argv0).display(), env::current_dir().unwrap().display(),
        env::var("CARGO_MANIFEST_DIR").unwrap())).unwrap();
    fs::rename(pending, ready).unwrap();
    if io::stdin().read_exact(&mut [0]).is_err() {
        process::exit(2);
    }
    let sibling = exe.parent().unwrap().join("helper");
    let output = Command::new(sibling).output().unwrap();
    assert!(output.status.success());
    assert_eq!(output.stdout, b"sibling-first\n");
    assert_eq!(fs::read(exe.parent().unwrap().join("libexample.so")).unwrap(), b"library-first");
    let output = Command::new(exe).arg("version").output().unwrap();
    assert!(output.status.success());
    assert_eq!(output.stdout, b"first\n");
    process::exit(23);
}
"#,
    )
    .unwrap();
    assert_success(
        &Command::new("rustc")
            .args(["--crate-name", "demo"])
            .arg(&source)
            .arg("-o")
            .arg(&published)
            .output()
            .unwrap(),
    );
    let stderr = scratch.path().join("first-run.stderr");
    let mut first = Running(
        command()
            .args(["run", "--bin", "demo", "--", "wait"])
            .stdin(Stdio::piped())
            .stderr(File::create(&stderr).unwrap())
            .spawn()
            .unwrap(),
    );
    let ready = wait_for_ready(&mut first.0, &scratch.path().join("ready"), &stderr);
    let lines: Vec<_> = ready.lines().map(Path::new).collect();
    let snapshot = lines[0];
    let run_state = snapshot.parent().unwrap().parent().unwrap();
    assert!(snapshot.starts_with(scratch.path().join("home")));
    assert_eq!(run_state.parent().unwrap().file_name().unwrap(), "runs");
    let original = fs::canonicalize(&published).unwrap();
    assert_ne!(snapshot, original);
    assert_eq!(lines[1], original);
    assert_eq!(lines[2], checkout);
    assert_eq!(lines[3], checkout);

    fs::write(&sibling, b"#!/bin/sh\nprintf 'sibling-second\\n'\n").unwrap();
    fs::write(
        checkout.join("target/debug/libexample.so"),
        b"library-second",
    )
    .unwrap();
    let replacement = scratch.path().join("replacement");
    fs::write(&replacement, b"#!/bin/sh\nprintf 'second\\n'\n").unwrap();
    let rebuilt = command()
        .env("REBUILD_WITH", &replacement)
        .args(["build", "--admission-budget", "5s", "--bin", "demo"])
        .output()
        .unwrap();
    assert_success(&rebuilt);
    let build_dirs = fs::read_to_string(scratch.path().join("build-dirs")).unwrap();
    let dirs: Vec<_> = build_dirs.lines().collect();
    assert_eq!(dirs.len(), 2, "{build_dirs}");
    assert_eq!(dirs[0], dirs[1], "{build_dirs}");
    let new_binary = Command::new(&published).output().unwrap();
    assert_success(&new_binary);
    assert_eq!(new_binary.stdout, b"second\n");
    assert!(first.0.try_wait().unwrap().is_none());

    first.0.stdin.take().unwrap().write_all(b"x").unwrap();
    assert_eq!(
        first.0.wait().unwrap().code(),
        Some(23),
        "{}",
        fs::read_to_string(stderr).unwrap()
    );
    assert!(!run_state.exists(), "completed run state still exists");
}

#[test]
fn converted_run_keeps_its_lease_when_snapshot_preparation_fails() {
    let scratch = Scratch::new("run-fallback");
    let manifest = scratch.path().join("app/Cargo.toml");
    let (bin, _) = fake_run_cargo(scratch.path(), &manifest);
    let (checkout, pool, _) = whole_target_fixture(&scratch, &bin);
    adopt_profile_outputs(&scratch, &bin, &pool, &checkout);
    let state_home = if cfg!(target_os = "macos") {
        "home/Library/Application Support/oxide/state"
    } else {
        "home/.local/state/oxide"
    };
    let runs = scratch.path().join(state_home).join("runs");
    fs::create_dir_all(runs.parent().unwrap()).unwrap();
    fs::write(&runs, b"existing file").unwrap();

    let member = checkout.join("target/debug");
    let original = fs::canonicalize(&member).unwrap().join("demo");
    fs::write(
        &original,
        r#"#!/bin/sh
printf '%s\n%s\n' "$0" "$$" > "$RUN_READY.pending" || exit 1
mv "$RUN_READY.pending" "$RUN_READY" || exit 1
IFS= read -r line || exit 2
exit 23
"#,
    )
    .unwrap();
    fs::set_permissions(&original, fs::Permissions::from_mode(0o755)).unwrap();
    let published = member.join("demo");
    let ready = scratch.path().join("ready");
    let stderr = scratch.path().join("fallback.stderr");
    let mut run = Running(
        run_command(&scratch, &bin, &pool, &manifest, &published)
            .env("RUN_READY", &ready)
            .env("OXIDE_COMPILER_CACHE", "off")
            .args(["run", "--bin", "demo"])
            .stdin(Stdio::piped())
            .stderr(File::create(&stderr).unwrap())
            .spawn()
            .unwrap(),
    );
    let ready = wait_for_ready(&mut run.0, &ready, &stderr);
    let (program, pid) = ready.trim_end().split_once('\n').unwrap();
    assert_eq!(Path::new(program), original);
    let group: i32 = pid.parse().unwrap();
    let state = || -> Value {
        serde_json::from_slice(&fs::read(pool.join("oxide-managed/state.json")).unwrap()).unwrap()
    };
    // The child can reach its readiness marker before Oxide records the
    // spawned group. Wait for that publication while the child is blocked.
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let running = state();
        if running["records"].as_array().unwrap().iter().any(|record| {
            record["phase"] == "running"
                && record["lease_id"].is_string()
                && record["process_group"] == group
        }) {
            break;
        }
        assert!(
            run.0.try_wait().unwrap().is_none() && Instant::now() < deadline,
            "expected a held lease for program group {group}: {running}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let warning = fs::read_to_string(&stderr).unwrap();
    assert!(
        warning.contains("could not prepare the run snapshot"),
        "{warning}"
    );
    assert!(
        warning.contains("falling back to the original executable"),
        "{warning}"
    );

    run.0.stdin.take().unwrap().write_all(b"x\n").unwrap();
    assert_eq!(run.0.wait().unwrap().code(), Some(23));
    let finished = state();
    assert!(
        finished["records"]
            .as_array()
            .unwrap()
            .iter()
            .all(|record| record["phase"] == "idle"),
        "expected the fallback to return its lease: {finished}"
    );
    assert_eq!(fs::read(&runs).unwrap(), b"existing file");
}

fn adopt_profile_outputs(scratch: &Scratch, bin: &Path, pool: &Path, checkout: &Path) {
    for action in ["detach", "adopt"] {
        assert_success(
            &private_env(scratch.path(), bin, pool)
                .current_dir(checkout)
                .args(["outputs", action])
                .output()
                .unwrap(),
        );
    }
    assert!(checkout.join("target/debug").is_symlink());
}

fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn wait_for_ready(child: &mut Child, path: &Path, stderr: &Path) -> String {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        match fs::read_to_string(path) {
            Ok(ready) => return ready,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
            Err(error) => panic!("{error}"),
        }
        assert!(
            child.try_wait().unwrap().is_none() && Instant::now() < deadline,
            "program never started: {}",
            fs::read_to_string(stderr).unwrap()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        // EOF lets the fixture program exit even if an assertion failed before
        // releasing it. Oxide then reaps the program and closes its run state.
        self.0.stdin.take();
        let _ = self.0.wait();
    }
}
