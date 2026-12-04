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
    let kache = bin.join("kache");
    fs::write(&kache, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(kache, fs::Permissions::from_mode(0o755)).unwrap();
    fs::create_dir_all(&cache).unwrap();
    let script = bin.join("cargo");
    fs::write(&script, "#!/bin/sh\nprintf '%s\\n' \"$*\" \"$CARGO_TARGET_DIR\" \"$CARGO_HOME\" \"$CARGO_BUILD_BUILD_DIR\" \"$CARGO_BUILD_TARGET_DIR\" \"$CARGO_PROFILE_DEV_DEBUG\" \"$CARGO_PROFILE_DEV_BUILD_OVERRIDE_DEBUG\" \"$RUSTC_WRAPPER\"\n").unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    for allow_wrapper in [false, true] {
        let mut cmd = private_env(root, &bin, &pool);
        cmd.args(["check", "--no-dep-debug"])
            .env("BARGE_WORK_DIR", root)
            .env("BARGE_CACHE_DIR", &cache)
            .env("BARGE_SHARED_CACHE_DIR", root.join("shared"))
            .env("OXIDE_PLATFORM", "invalid platform")
            .env("CARGO_BUILD_BUILD_DIR", "wrong")
            .env("CARGO_BUILD_TARGET_DIR", "wrong")
            .env("RUSTC_WRAPPER", "wrong");
        if allow_wrapper {
            cmd.env("OXIDE_ALLOW_RUSTC_WRAPPER", "1");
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
        assert_eq!(&lines[3..7], &["", "", "line-tables-only", ""]);
        assert_eq!(lines[7], if allow_wrapper { "wrong" } else { "" });
    }
    let out = private_env(root, &bin, &pool)
        .args(["exec", "--profile", "debug", "--"])
        .arg(&script)
        .env("BARGE_WORK_DIR", root)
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
    for invalid in [&cache, &root.join("file")] {
        if invalid.ends_with("file") {
            fs::write(invalid, "not a directory").unwrap();
        }
        let out = private_env(root, &bin, &pool)
            .args(["check"])
            .env("BARGE_WORK_DIR", root)
            .env("BARGE_CACHE_DIR", invalid)
            .output()
            .unwrap();
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("BARGE_CACHE_DIR"));
    }
    fs::create_dir(&cache).unwrap();
    let out = private_env(root, &bin, &pool)
        .args(["check", "--platform", "linux"])
        .env("BARGE_WORK_DIR", root)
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
        .env("BARGE_WORK_DIR", root)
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
        .env("BARGE_WORK_DIR", root)
        .env("BARGE_CACHE_DIR", &cache)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(125));
    assert!(!pool.exists());
}

#[test]
fn partial_slot_environment_keeps_host_placement_and_tool_flags_survive_in_slot() {
    let scratch = Scratch::new();
    let root = scratch.path();
    let bin = root.join("bin");
    let pool = root.join("pool");
    let cache = root.join("cache");
    fs::create_dir_all(&bin).unwrap();
    fs::create_dir_all(&cache).unwrap();
    for (work, cache_value) in [
        (None, None),
        (Some("work"), None),
        (None, Some("cache")),
        (Some(""), Some("cache")),
        (Some("work"), Some("")),
    ] {
        let mut cmd = private_env(root, &bin, &pool);
        cmd.args(["check"])
            .env("OXIDE_PLATFORM", "invalid platform");
        if let Some(value) = work {
            cmd.env("BARGE_WORK_DIR", value);
        }
        if let Some(value) = cache_value {
            cmd.env("BARGE_CACHE_DIR", value);
        }
        let out = cmd.output().unwrap();
        assert!(!out.status.success());
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("OXIDE_PLATFORM"),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let cargo = bin.join("cargo");
    fs::write(&cargo, "#!/bin/sh\nprintf '%s\\n' \"$*\"\n").unwrap();
    fs::set_permissions(&cargo, fs::Permissions::from_mode(0o755)).unwrap();
    let out = private_env(root, &bin, &pool)
        .args(["ndk", "--platform", "21", "build"])
        .env("BARGE_WORK_DIR", root)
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
        "ndk --platform 21 build"
    );
    assert!(!pool.exists());
}

#[test]
fn in_slot_budget_reports_stop_and_spawn_failure() {
    use std::io::Read;
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt;

    let scratch = Scratch::new();
    let root = scratch.path();
    let bin = root.join("bin");
    let cache = root.join("cache");
    let pool = root.join("pool");
    fs::create_dir_all(&bin).unwrap();
    fs::create_dir_all(&cache).unwrap();
    for (tool, expected_code, expected_outcome) in [
        ("/bin/sleep", 125, "execution_deadline"),
        ("/missing-in-slot-tool", 127, "spawn_failure"),
    ] {
        let (mut reader, writer) = std::io::pipe().unwrap();
        let fd = writer.as_raw_fd();
        // SAFETY: the pipe is new and the writer owns this descriptor.
        assert_eq!(
            unsafe { libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK) },
            0
        );
        let mut cmd = private_env(root, &bin, &pool);
        cmd.args(["exec", "--execution-budget", "100ms", "--budget-events"])
            .arg(fd.to_string())
            .args(["--", tool, "10"])
            .env("BARGE_WORK_DIR", root)
            .env("BARGE_CACHE_DIR", &cache);
        // SAFETY: only fcntl is called in the child and writer stays open until spawn.
        unsafe {
            cmd.pre_exec(move || {
                if libc::fcntl(writer.as_raw_fd(), libc::F_SETFD, 0) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let out = cmd.output().unwrap();
        drop(cmd);
        let mut events = String::new();
        reader.read_to_string(&mut events).unwrap();
        assert_eq!(out.status.code(), Some(expected_code));
        let finished: serde_json::Value = events
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .find(|event| event["event"] == "finished")
            .expect("finished event");
        assert_eq!(finished["outcome"], expected_outcome);
        assert_eq!(finished["exit_code"], expected_code);
        if expected_code == 125 {
            assert!(
                String::from_utf8_lossy(&out.stderr).contains("stopped by the execution budget")
            );
        }
    }
}
