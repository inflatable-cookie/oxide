use super::{private_env, Scratch};
use std::fs;
use std::os::unix::fs::PermissionsExt;

#[test]
fn in_slot_wires_cargo_and_exec_without_local_custody() {
    let scratch = Scratch::new();
    let root = scratch.path();
    let bin = root.join("bin");
    let cache = root.join("cache");
    let pool = root.join("absent-pool");
    fs::create_dir_all(&bin).unwrap();
    fs::create_dir_all(&cache).unwrap();
    let script = bin.join("cargo");
    fs::write(&script, "#!/bin/sh\nprintf '%s\\n' \"$*\" \"$CARGO_TARGET_DIR\" \"$CARGO_HOME\" \"$CARGO_BUILD_BUILD_DIR\" \"$CARGO_BUILD_TARGET_DIR\" \"$CARGO_PROFILE_DEV_DEBUG\" \"$CARGO_PROFILE_DEV_BUILD_OVERRIDE_DEBUG\" \"$RUSTC_WRAPPER\"\n").unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    for explicit in [false, true] {
        let mut cmd = private_env(root, &bin, &pool);
        cmd.args(["check", "--no-dep-debug"])
            .env("BARGE_CACHE_DIR", &cache)
            .env("BARGE_SHARED_CACHE_DIR", root.join("shared"))
            .env("OXIDE_PLATFORM", "invalid platform")
            .env("CARGO_BUILD_BUILD_DIR", "wrong")
            .env("CARGO_BUILD_TARGET_DIR", "wrong")
            .env("RUSTC_WRAPPER", "wrong");
        if explicit {
            cmd.env("BARGE_IN_SLOT", "1");
        }
        let out = cmd.output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let text = String::from_utf8(out.stdout).unwrap();
        let lines: Vec<_> = text.lines().collect();
        assert_eq!(lines[0], "check --config profile.dev.package.\"*\".debug=0");
        assert_eq!(lines[1], cache.join("target").to_str().unwrap());
        assert_eq!(lines[2], root.join("shared/cargo").to_str().unwrap());
        assert_eq!(&lines[3..], &["", "", "line-tables-only", "", ""]);
    }
    let out = private_env(root, &bin, &pool)
        .args(["exec", "--profile", "debug", "--"])
        .arg(&script)
        .env("BARGE_CACHE_DIR", &cache)
        .env("CARGO_HOME", root.join("inherited"))
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8(out.stdout).unwrap();
    let lines: Vec<_> = text.lines().collect();
    assert_eq!(lines[1], cache.join("target").to_str().unwrap());
    assert_eq!(lines[2], root.join("inherited").to_str().unwrap());
    assert_eq!(&lines[5..7], &["full", "full"]);
    assert!(!pool.exists());
}

#[test]
fn in_slot_refuses_invalid_cache_and_explicit_remote_platform() {
    let scratch = Scratch::new();
    let root = scratch.path();
    let bin = root.join("bin");
    let pool = root.join("pool");
    fs::create_dir_all(&bin).unwrap();
    let cache = root.join("cache");
    for invalid in [None, Some(cache.as_path())] {
        let mut cmd = private_env(root, &bin, &pool);
        cmd.args(["check"]).env("BARGE_IN_SLOT", "1");
        if let Some(path) = invalid {
            cmd.env("BARGE_CACHE_DIR", path);
        }
        let out = cmd.output().unwrap();
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("BARGE_CACHE_DIR"));
    }
    fs::create_dir(&cache).unwrap();
    let out = private_env(root, &bin, &pool)
        .args(["check", "--platform", "linux"])
        .env("BARGE_CACHE_DIR", &cache)
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("already running inside a Barge slot"));
    assert!(!pool.exists());
}

#[test]
fn in_slot_runs_cargo_run_and_honours_execution_budget() {
    let scratch = Scratch::new();
    let root = scratch.path();
    let bin = root.join("bin");
    let cache = root.join("cache");
    let pool = root.join("pool");
    fs::create_dir_all(&bin).unwrap();
    fs::create_dir_all(&cache).unwrap();
    let cargo = bin.join("cargo");
    fs::write(&cargo, "#!/bin/sh\nprintf '%s\n' \"$*\"\n").unwrap();
    fs::set_permissions(&cargo, fs::Permissions::from_mode(0o755)).unwrap();
    let out = private_env(root, &bin, &pool)
        .args([
            "run",
            "--platform",
            "local",
            "--no-dep-debug",
            "--",
            "hello",
        ])
        .env("BARGE_CACHE_DIR", &cache)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8(out.stdout).unwrap().trim(),
        "run --config profile.dev.package.\"*\".debug=0 -- hello"
    );
    let out = private_env(root, &bin, &pool)
        .args([
            "exec",
            "--execution-budget",
            "100ms",
            "--",
            "/bin/sleep",
            "10",
        ])
        .env("BARGE_CACHE_DIR", &cache)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(125));
    assert!(!pool.exists());
}
