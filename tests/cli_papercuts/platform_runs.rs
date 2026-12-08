//! oxide#384 at the process boundary: platform requests that resolve here run
//! as usual through real Cargo, and record their result. The private Barge
//! account declares no machine, so nothing is contacted.

use super::{fake_cargo, private_env, Scratch};
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn git(directory: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(directory)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args([
            "-c",
            "user.name=fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

#[test]
fn artifact_commands_refuse_a_platform_before_any_effect() {
    let scratch = Scratch::new("cli-papercuts");
    let (bin, log) = fake_cargo(scratch.path(), &scratch.path().join("Cargo.toml"));
    let pool = scratch.path().join("pool");
    for args in [
        &["run", "--platform=linux-any"][..],
        &["exec", "--run-result", "result.json", "--", "make"],
        &["nextest", "list", "--platform", "linux-any"],
        &["fmt", "--platform", "linux-any"],
    ] {
        let output = private_env(scratch.path(), &bin, &pool)
            .current_dir(scratch.path())
            .args(args)
            .output()
            .unwrap();
        assert!(!output.status.success(), "{args:?} succeeded");
        let stderr = String::from_utf8_lossy(&output.stderr);
        let flag = if args[0] == "exec" {
            "--run-result"
        } else {
            "--platform"
        };
        assert!(stderr.contains(flag), "{args:?}: {stderr}");
        assert!(!log.exists(), "{args:?} invoked Cargo");
        assert!(!pool.exists(), "{args:?} created a pool");
    }
}

#[test]
fn oxide_platform_environment_does_not_request_placement() {
    let scratch = Scratch::new("cli-papercuts");
    let root = scratch.path();
    let (bin, log) = fake_cargo(root, &root.join("Cargo.toml"));
    let pool = root.join("pool");
    let barge = root.join("barge");
    fs::write(root.join("Cargo.toml"), "[workspace]\n").unwrap();

    let output = private_env(root, &bin, &pool)
        .current_dir(root)
        .env("OXIDE_PLATFORM", "invalid platform")
        .env("OXIDE_POOL_CREATE", "1")
        .env("BARGE_STATE_DIR", &barge)
        .args(["check", "--offline"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(!stderr.contains("oxide: remote "), "{stderr}");
    assert!(!barge.exists(), "ignored environment opened Barge");
    assert!(
        fs::read_to_string(log)
            .unwrap()
            .lines()
            .any(|line| line.contains("check")),
        "Cargo was not run"
    );
}

#[test]
fn exec_keeps_its_local_tool_and_only_places_direct_cargo_verification() {
    let scratch = Scratch::new("cli-papercuts");
    let root = scratch.path();
    let app = root.join("app");
    let pool = root.join("pool");
    let barge = root.join("barge");
    let manifest = app.join("Cargo.toml");
    fs::create_dir_all(&app).unwrap();
    fs::write(&manifest, "[workspace]\n").unwrap();
    fs::write(app.join(".gitignore"), "target\n").unwrap();
    git(&app, &["init", "--quiet"]);
    git(&app, &["add", "-A"]);
    git(&app, &["commit", "--quiet", "-m", "fixture"]);
    let (bin, log) = fake_cargo(root, &manifest);
    std::os::unix::fs::symlink(bin.join("cargo"), bin.join("python3")).unwrap();
    let foreign = if cfg!(target_os = "linux") {
        "darwin-x86_64"
    } else {
        "linux-x86_64"
    };
    let invoke = |args: &[&str]| {
        let mut command = private_env(root, &bin, &pool);
        command
            .current_dir(&app)
            .env("OXIDE_POOL_CAP", "1GiB")
            .env("OXIDE_POOL_CREATE", "1")
            .env("BARGE_STATE_DIR", &barge)
            .args(["exec", "--admission-budget", "20s"])
            .args(args);
        let output = command.output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        assert!(output.status.success(), "{args:?}: {stderr}");
        assert!(stderr.contains("build+execute strategy"), "{stderr}");
        stderr
    };

    for (args, forwarded, note) in [
        (
            &["--platform", foreign, "--", "cargo", "build"][..],
            "build",
            "--platform",
        ),
        (
            &["--platform", foreign, "--", "python3", "x.py"],
            "x.py",
            "--platform",
        ),
        (
            &["--platform", foreign, "--", "sh", "-c", "exec cargo run"],
            "run",
            "--platform",
        ),
        (
            &["--platform", foreign, "--", "cargo", "--locked", "test"],
            "--locked test",
            "--platform",
        ),
        (
            &["--platform", foreign, "--", "cargo", "nextest", "list"],
            "nextest list",
            "--platform",
        ),
        (
            &[
                "--platform",
                foreign,
                "--",
                bin.join("cargo").to_str().unwrap(),
                "check",
            ],
            "check",
            "--platform",
        ),
    ] {
        let stderr = invoke(args);
        assert!(
            stderr.contains(&format!("{note} applies")),
            "{args:?}: {stderr}"
        );
        assert!(!barge.exists(), "{args:?} opened Barge");
        assert_eq!(
            fs::read_to_string(&log).unwrap().lines().last(),
            Some(forwarded)
        );
    }
    for args in [
        &["--", "cargo", "test", "--workspace"][..],
        &["--platform=local", "--", "cargo", "test", "--workspace"],
    ] {
        let stderr = invoke(args);
        assert!(!stderr.contains("applies to"), "{stderr}");
        assert!(!barge.exists(), "{args:?} opened Barge");
        assert_eq!(
            fs::read_to_string(&log).unwrap().lines().last(),
            Some("test --workspace")
        );
    }
    let stderr = invoke(&["--platform=host", "--", "cargo", "+1.97.1", "check"]);
    assert!(stderr.contains("oxide: placement: host"), "{stderr}");
    assert_eq!(
        fs::read_to_string(log).unwrap().lines().last(),
        Some("+1.97.1 check")
    );
}

#[test]
fn help_stays_cargos_help_around_the_platform_flags() {
    let scratch = Scratch::new("cli-papercuts");
    let (bin, log) = fake_cargo(scratch.path(), &scratch.path().join("Cargo.toml"));
    let pool = scratch.path().join("pool");
    for (args, forwarded) in [
        (
            &[
                "check",
                "--platform",
                "linux-any",
                "--run-result=r.json",
                "-h",
            ][..],
            "check -h\n",
        ),
        (
            &["test", "--platform", "--help"],
            "test --platform --help\n",
        ),
    ] {
        let _ = fs::remove_file(&log);
        let output = private_env(scratch.path(), &bin, &pool)
            .current_dir(scratch.path())
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}");
        assert_eq!(fs::read_to_string(&log).unwrap(), forwarded, "{args:?}");
        assert!(!pool.exists(), "{args:?} created a pool");
    }
}

#[test]
fn a_local_placement_runs_here_and_records_the_result() {
    let scratch = Scratch::new("cli-papercuts");
    let root = scratch.path();
    let app = root.join("app");
    let pool = root.join("pool");
    fs::create_dir_all(app.join("src")).unwrap();
    fs::write(
        app.join("Cargo.toml"),
        "[package]\nname = 'platform-app'\nversion = '0.0.0'\nedition = '2024'\n[workspace]\n",
    )
    .unwrap();
    fs::write(app.join("src/lib.rs"), "pub fn value() -> u8 { 42 }\n").unwrap();
    fs::write(app.join(".gitignore"), "target\nCargo.lock\n").unwrap();
    git(&app, &["init", "--quiet"]);
    git(&app, &["add", "-A"]);
    git(&app, &["commit", "--quiet", "-m", "fixture"]);
    let rustup_home = std::env::var_os("RUSTUP_HOME").map_or_else(
        || PathBuf::from(std::env::var_os("HOME").unwrap()).join(".rustup"),
        PathBuf::from,
    );
    let record = root.join("result.json");
    let invoke = |args: &[&str], variables: &[(&str, &str)]| -> Output {
        let mut command = private_env(root, &root.join("bin"), &pool);
        command
            .current_dir(&app)
            .env("RUSTUP_HOME", &rustup_home)
            .env("RUSTUP_TOOLCHAIN", "1.100.0")
            .env("RUSTUP_AUTO_INSTALL", "0")
            .env("OXIDE_POOL_CAP", "1GiB")
            .env("OXIDE_POOL_CREATE", "1")
            .env("OXIDE_MAX_ACTIVE", "1")
            .env("BARGE_STATE_DIR", root.join("barge"))
            .envs(variables.iter().copied())
            .args(args);
        command.output().unwrap()
    };
    let read = || -> Value { serde_json::from_slice(&fs::read(&record).unwrap()).unwrap() };

    let output = invoke(
        &[
            "check",
            "--admission-budget",
            "20s",
            "--offline",
            "--platform",
            "any",
        ],
        &[("OXIDE_RUN_RESULT", record.to_str().unwrap())],
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert_eq!(
        stderr.matches("oxide: placement: host").count(),
        1,
        "{stderr}"
    );
    assert!(
        stderr.contains("oxide: quick profile, build strategy"),
        "{stderr}"
    );
    let result = read();
    assert_eq!(result["machine"], "local", "{result}");
    assert_eq!(result["outcome"]["kind"], "exited", "{result}");
    assert_eq!(result["outcome"]["code"], 0, "{result}");
    assert_eq!(result["tree"], git(&app, &["rev-parse", "HEAD^{tree}"]));
    assert_eq!(result["base"], git(&app, &["rev-parse", "HEAD"]));
    assert_eq!(result["patch_digest"], Value::Null);
    assert_eq!(result["command"][1], "check");
    assert!(
        result["toolchain"]
            .as_str()
            .unwrap()
            .starts_with("rustc 1.100.0"),
        "{result}"
    );

    let library = invoke(
        &[
            "build",
            "--lib",
            "--offline",
            "--platform",
            "any",
            "--run-result",
            record.to_str().unwrap(),
        ],
        &[],
    );
    assert!(
        library.status.success(),
        "{}",
        String::from_utf8_lossy(&library.stderr)
    );
    assert!(app.join("target/debug/libplatform_app.rlib").is_file());
    assert_eq!(read()["machine"], "local");

    // Both explicit local and Barge's eligible host placement use ordinary
    // build admission and publish to the same target directory.
    fs::write(app.join("src/main.rs"), "fn main() {}\n").unwrap();
    for args in [
        &["check", "--offline", "--platform", "local"][..],
        &["build", "--offline", "--platform", "local"],
        &["build", "--offline", "--platform", "any"],
    ] {
        let output = invoke(args, &[]);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{args:?}: {stderr}");
        assert!(!stderr.contains("--platform applies"), "{stderr}");
    }
    assert!(app.join("target/debug/platform-app").is_file());
    let output = invoke(
        &[
            "check",
            "--admission-budget",
            "20s",
            "--platform",
            "local",
            "--offline",
        ],
        &[],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    // A failing command keeps its code, here and in the record.
    fs::write(app.join("src/lib.rs"), "pub fn value() -> u8 { false }\n").unwrap();
    let output = invoke(
        &[
            "check",
            "--admission-budget",
            "20s",
            "--platform",
            "any",
            "--offline",
            "--run-result",
            record.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(
        output.status.code(),
        Some(101),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let result = read();
    assert_eq!(result["outcome"]["code"], 101, "{result}");
    assert_ne!(result["tree"], git(&app, &["rev-parse", "HEAD^{tree}"]));
    assert!(result["patch_digest"]
        .as_str()
        .unwrap()
        .starts_with("sha256:"));

    // Nothing here serves a foreign platform, so nothing runs.
    let foreign = if cfg!(target_os = "linux") {
        "darwin-x86_64"
    } else {
        "linux-x86_64"
    };
    let output = invoke(&["check", "--offline", "--platform", foreign], &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("no matching platform"), "{stderr}");
    assert!(!stderr.contains("Checking"), "{stderr}");

    // Suffixed needs reach placement and record `requested_platform` and the
    // summary note; unreadable display-only targets are skipped and named.
    fs::create_dir_all(root.join("barge")).unwrap();
    fs::write(
        root.join("barge/run-targets.json"),
        serde_json::json!({
            "remote": [{
                "machine": "display-vm",
                "platform": foreign,
                "max": 1,
                "display_only": true,
                "capabilities": {"display": true},
                "wake_timeout_s": 90
            }]
        })
        .to_string(),
    )
    .unwrap();
    fs::write(app.join("src/lib.rs"), "pub fn value() -> u8 { 42 }\n").unwrap();
    let output = invoke(
        &[
            "check",
            "--admission-budget",
            "20s",
            "--offline",
            "--platform",
            "any+cores=1",
            "--run-result",
            record.to_str().unwrap(),
        ],
        &[],
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(
        stderr.contains("oxide: placement: host:")
            && stderr.contains(
                "display-vm skipped (run-targets field \"wake_timeout_s\" needs a newer Barge)"
            ),
        "{stderr}"
    );
    assert!(stderr.contains("platform any+cores=1"), "{stderr}");
    assert_eq!(read()["requested_platform"], "any+cores=1");

    let output = invoke(&["check", "--offline", "--platform", "any+gpu"], &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("unmet capability"), "{stderr}");
}

#[test]
fn a_real_in_slot_build_publishes_fresh_final_outputs_for_barge_to_collect() {
    use std::os::unix::fs::PermissionsExt;
    let scratch = Scratch::new("cli-papercuts");
    let root = scratch.path();
    let app = root.join("app");
    let cache = root.join("cache");
    let pool = root.join("pool");
    fs::create_dir_all(app.join("src")).unwrap();
    fs::create_dir(&cache).unwrap();
    fs::write(
        app.join("Cargo.toml"),
        "[package]\nname = 'placed-app'\nversion = '0.0.0'\nedition = '2024'\n",
    )
    .unwrap();
    fs::write(app.join("src/main.rs"), "fn main() {}\n").unwrap();
    let rustup_home = std::env::var_os("RUSTUP_HOME").map_or_else(
        || PathBuf::from(std::env::var_os("HOME").unwrap()).join(".rustup"),
        PathBuf::from,
    );
    let data = serde_json::json!({
        "workspace": "",
        "paths": ["target/debug/placed-app"],
        "args": ["--offline", "--bin", "placed-app"]
    })
    .to_string();
    let mut command = private_env(root, &root.join("bin"), &pool);
    let output = command
        .current_dir(&app)
        .env("RUSTUP_HOME", rustup_home)
        .env("RUSTUP_TOOLCHAIN", "1.100.0")
        .env("RUSTUP_AUTO_INSTALL", "0")
        .env("BARGE_WORK_DIR", &app)
        .env("BARGE_CACHE_DIR", &cache)
        .env("OXIDE_COMPILER_CACHE", "off")
        .args(["__oxide-barge-build", &data])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let final_dir = app.join(".oxide-build-outputs");
    let binary = final_dir.join("target/debug/placed-app");
    assert_ne!(
        fs::metadata(binary).unwrap().permissions().mode() & 0o111,
        0
    );
    assert_eq!(fs::read(final_dir.join("executable")).unwrap(), b"1");
    assert!(!app.join("target").exists());
    assert!(cache.join("oxide-build/debug").is_dir());
    assert!(!pool.exists());
}
