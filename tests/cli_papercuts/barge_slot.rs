use super::{private_env as base_private_env, Scratch};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

fn private_env(root: &Path, bin: &Path, pool: &Path) -> Command {
    let mut command = base_private_env(root, bin, pool);
    command
        .current_dir(root)
        .env("OXIDE_TASK_SCRATCH_ROOT", root);
    command
}

const KACHE_MUTATORS: [&str; 7] = [
    "KACHE_AUTO_CLEAN_ORPHANED_TARGETS",
    "KACHE_AUTO_SHARE_TARGET_FILES",
    "KACHE_AUTO_CLEAN_UNUSED_UNITS_DAYS",
    "KACHE_AUTO_CLEAN_OUTDATED_UNITS",
    "KACHE_AUTO_CLEAN_IDLE_TARGETS_DAYS",
    "KACHE_AUTO_RECOVER_TARGETS",
    "KACHE_SEED_NEW_TARGETS",
];

/// The debug test hook keeps the shared runtime relative to the child's working
/// directory, so a recorded Kache path resolves against it.
fn child_path(root: &Path, value: &str) -> PathBuf {
    let path = PathBuf::from(value);
    if path.is_absolute() {
        path
    } else {
        root.join(path)
    }
}

#[test]
fn in_slot_wires_cargo_and_exec_without_local_custody() {
    let scratch = Scratch::new("cli-papercuts");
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
fn in_slot_kache_is_shared_capped_and_used_by_cargo_and_exec() {
    let scratch = Scratch::new("cli-papercuts");
    let root = scratch.path();
    let bin = root.join("bin");
    let pool = root.join("absent-pool");
    let cache = root.join("cache");
    let shared = root.join("shared");
    fs::create_dir_all(&bin).unwrap();
    fs::create_dir_all(&cache).unwrap();
    fs::create_dir_all(&shared).unwrap();
    let cargo = bin.join("cargo");
    fs::write(&cargo, "#!/bin/sh\n/usr/bin/env > \"$RECORD\"\n").unwrap();
    fs::set_permissions(&cargo, fs::Permissions::from_mode(0o755)).unwrap();
    let kache = bin.join("kache");
    fs::write(
        &kache,
        "#!/bin/sh\nif [ \"$1\" = daemon ] && [ \"$2\" = start ]; then exit 0; fi\nexec \"$@\"\n",
    )
    .unwrap();
    fs::set_permissions(&kache, fs::Permissions::from_mode(0o755)).unwrap();

    for (args, record) in [
        (vec!["check".to_owned()], root.join("cargo.env")),
        (
            vec![
                "exec".to_owned(),
                "--".to_owned(),
                cargo.display().to_string(),
            ],
            root.join("exec.env"),
        ),
    ] {
        let output = private_env(root, &bin, &pool)
            .args(args)
            .env("BARGE_WORK_DIR", root)
            .env("BARGE_CACHE_DIR", &cache)
            .env("BARGE_SHARED_CACHE_DIR", &shared)
            .env("TMPDIR", root.parent().unwrap())
            .env("RECORD", &record)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let env = super::environment_file(&record);
        assert!(
            !env["RUSTC_WRAPPER"].is_empty(),
            "Kache was not selected: {env:#?}"
        );
        let shim = child_path(root, &env["RUSTC_WRAPPER"]);
        assert_ne!(shim, kache);
        assert_eq!(
            fs::metadata(&shim).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            env["KACHE_CACHE_DIR"],
            shared.join("kache").to_str().unwrap()
        );
        assert_eq!(env["KACHE_MAX_SIZE"], "12GiB");
        assert_eq!(env["KACHE_LOCAL_ONLY"], "1");
        assert_eq!(env["KACHE_HOST_CONFIG"], "");
        let runtime = child_path(root, &env["KACHE_RUNTIME_DIR"]);
        assert_eq!(
            fs::metadata(runtime).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert!(env["KACHE_SOCKET_PATH"].len() < 100);
        for name in KACHE_MUTATORS {
            assert_eq!(env[name], "0", "{name}");
        }
        let config = fs::read_to_string(child_path(root, &env["KACHE_CONFIG"])).unwrap();
        assert!(
            config.contains(&format!(
                "local_store = {:?}",
                shared.join("kache").to_str().unwrap()
            )),
            "{config}"
        );
        assert!(config.contains("local_max_size = \"12GiB\""), "{config}");
        for setting in [
            "auto_clean_orphaned_targets = false",
            "auto_share_target_files = false",
            "auto_clean_unused_units_days = 0",
            "auto_clean_outdated_units = false",
            "auto_clean_idle_targets_days = 0",
            "auto_recover_targets = false",
            "seed_new_targets = false",
        ] {
            assert!(config.contains(setting), "{setting}: {config}");
        }
        assert!(config.contains("local_only = true"), "{config}");
        assert!(config.contains("ignore_env = false"), "{config}");
        assert!(
            config.contains("daemon_idle_timeout_secs = 1800"),
            "{config}"
        );
    }
    assert!(!pool.exists());
}

#[test]
#[allow(unsafe_code, reason = "Calls libc geteuid")]
fn in_slot_kache_uses_short_socket_path_without_host_pool_notice() {
    let scratch = Scratch::new("cli-papercuts");
    let root = scratch.path();
    let task_root = root.join(format!("task-scratch-{}", "x".repeat(120)));
    let work_dir = task_root.join("work");
    let bin = task_root.join("bin");
    let pool = task_root.join("absent-pool");
    let cache = task_root.join("cache");
    let shared = task_root.join("shared");
    let long_tmp = task_root.join("runs/barged/builds/slot-0123456789abcdef-2/tmp");
    fs::create_dir_all(&bin).unwrap();
    fs::create_dir_all(&work_dir).unwrap();
    fs::create_dir_all(&cache).unwrap();
    fs::create_dir_all(&shared).unwrap();
    fs::create_dir_all(&long_tmp).unwrap();
    assert!(long_tmp.as_os_str().as_bytes().len() > 75);
    assert!(task_root.as_os_str().as_bytes().len() > 100);

    let cargo = bin.join("cargo");
    let record = task_root.join("cargo.env");
    fs::write(&cargo, "#!/bin/sh\n/usr/bin/env > \"$RECORD\"\n").unwrap();
    fs::set_permissions(&cargo, fs::Permissions::from_mode(0o755)).unwrap();
    let kache = bin.join("kache");
    fs::write(
        &kache,
        "#!/bin/sh\nif [ \"$1\" = daemon ] && [ \"$2\" = start ]; then exit 0; fi\nexec \"$@\"\n",
    )
    .unwrap();
    fs::set_permissions(&kache, fs::Permissions::from_mode(0o755)).unwrap();

    let output = private_env(&task_root, &bin, &pool)
        .current_dir(&work_dir)
        .arg("check")
        .env("BARGE_WORK_DIR", &work_dir)
        .env("BARGE_CACHE_DIR", &cache)
        .env("BARGE_SHARED_CACHE_DIR", &shared)
        .env("OXIDE_TASK_SCRATCH_ROOT", &task_root)
        .env("TMPDIR", &long_tmp)
        .env("TMP", &long_tmp)
        .env("TEMP", &long_tmp)
        .env("RECORD", &record)
        .env_remove("OXIDE_TEST_HOME_FROM_ENV")
        .env_remove("OXIDE_POOL")
        .output()
        .unwrap();
    let env = super::environment_file(&record);
    let runtime = PathBuf::from(&env["KACHE_RUNTIME_DIR"]);
    assert!(
        !runtime.is_absolute(),
        "test fallback should use a relative path"
    );
    let runtime_on_disk = work_dir.join(&runtime);
    let _runtime_cleanup = RemoveDirOnDrop(runtime_on_disk.clone());

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("private runtime socket path is too long"),
        "{stderr}"
    );
    assert!(!stderr.contains("using the account pool at"), "{stderr}");
    assert!(
        !env["RUSTC_WRAPPER"].is_empty(),
        "Kache was not selected: {env:#?}"
    );
    assert!(runtime_on_disk.starts_with(&task_root));
    let metadata = fs::symlink_metadata(&runtime_on_disk).unwrap();
    assert!(metadata.is_dir(), "runtime must not be a symlink");
    // SAFETY: geteuid has no arguments or memory preconditions.
    assert_eq!(metadata.uid(), unsafe { libc::geteuid() });
    assert_eq!(metadata.permissions().mode() & 0o777, 0o700);
    assert!(env["KACHE_SOCKET_PATH"].len() < 100, "{env:#?}");
}

struct RemoveDirOnDrop(std::path::PathBuf);

impl Drop for RemoveDirOnDrop {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn in_slot_kache_fails_closed_for_disabled_or_unsafe_inputs() {
    let scratch = Scratch::new("cli-papercuts");
    let root = scratch.path();
    let bin = root.join("bin");
    let pool = root.join("absent-pool");
    let cache = root.join("cache");
    let shared = root.join("shared");
    fs::create_dir_all(&bin).unwrap();
    fs::create_dir_all(&cache).unwrap();
    fs::create_dir_all(&shared).unwrap();
    let cargo = bin.join("cargo");
    fs::write(&cargo, "#!/bin/sh\n/usr/bin/env > \"$RECORD\"\n").unwrap();
    fs::set_permissions(&cargo, fs::Permissions::from_mode(0o755)).unwrap();
    let kache = bin.join("kache");
    fs::write(&kache, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&kache, fs::Permissions::from_mode(0o755)).unwrap();

    for (case, command) in [
        ("off", "check"),
        ("invalid-cache", "check"),
        ("missing-shared", "check"),
        ("invalid-shared", "check"),
        ("inherited-kache", "check"),
        ("missing-kache", "check"),
        ("unsafe-store", "check"),
        ("off-exec", "exec"),
        ("missing-shared-exec", "exec"),
        ("inherited-kache-exec", "exec"),
        ("missing-kache-exec", "exec"),
        ("unsafe-store-exec", "exec"),
    ] {
        let record = root.join(format!("{case}.env"));
        let mut cmd = private_env(root, &bin, &pool);
        if command == "exec" {
            cmd.args(["exec", "--"]).arg(&cargo);
        } else {
            cmd.arg("check");
        }
        cmd.env("BARGE_WORK_DIR", root)
            .env("BARGE_CACHE_DIR", &cache)
            .env("BARGE_SHARED_CACHE_DIR", &shared)
            .env("RECORD", &record)
            .env("PATH", &bin);
        match case.strip_suffix("-exec").unwrap_or(case) {
            "off" => {
                cmd.env("OXIDE_COMPILER_CACHE", "off");
            }
            "invalid-cache" => {
                cmd.env("OXIDE_COMPILER_CACHE", "invalid");
            }
            "missing-shared" => {
                cmd.env_remove("BARGE_SHARED_CACHE_DIR");
            }
            "invalid-shared" => {
                let invalid = root.join("shared-file");
                fs::write(&invalid, "not a directory").unwrap();
                cmd.env("BARGE_SHARED_CACHE_DIR", invalid);
            }
            "inherited-kache" => {
                cmd.env("KACHE_CONFIG", "external");
            }
            "missing-kache" => {
                fs::remove_file(&kache).unwrap();
            }
            "unsafe-store" => {
                let store = shared.join("kache");
                if !store.exists() {
                    fs::create_dir(&store).unwrap();
                }
                fs::set_permissions(store, fs::Permissions::from_mode(0o755)).unwrap();
            }
            _ => unreachable!("listed fail-closed case"),
        }
        let output = cmd.output().unwrap();
        assert!(
            output.status.success(),
            "{case}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let env = super::environment_file(&record);
        assert_eq!(env["RUSTC_WRAPPER"], "", "{case}");
        if case == "invalid-cache" {
            assert!(
                String::from_utf8_lossy(&output.stderr)
                    .contains("OXIDE_COMPILER_CACHE must be auto or off"),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        if case.starts_with("missing-kache") {
            fs::write(&kache, "#!/bin/sh\nexit 0\n").unwrap();
            fs::set_permissions(&kache, fs::Permissions::from_mode(0o755)).unwrap();
        }
    }
    assert!(!pool.exists());
}

#[test]
fn in_slot_refuses_invalid_cache_and_explicit_remote_platform() {
    let scratch = Scratch::new("cli-papercuts");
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
    let scratch = Scratch::new("cli-papercuts");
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
    let scratch = Scratch::new("cli-papercuts");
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
        cmd.args(["check", "--platform", "invalid"]);
        if let Some(value) = work {
            cmd.env("BARGE_WORK_DIR", value);
        }
        if let Some(value) = cache_value {
            cmd.env("BARGE_CACHE_DIR", value);
        }
        let out = cmd.output().unwrap();
        assert!(!out.status.success());
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("--platform"),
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
#[allow(unsafe_code, reason = "Calls libc fcntl")]
fn in_slot_budget_reports_stop_and_spawn_failure() {
    use std::io::Read;
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt;

    let scratch = Scratch::new("cli-papercuts");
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

#[test]
#[allow(unsafe_code, reason = "Calls libc openpty")]
fn in_slot_exec_detaches_terminal_input_and_times_child() {
    use std::os::fd::FromRawFd;
    use std::process::Stdio;
    let scratch = Scratch::new("cli-papercuts");
    let root = scratch.path();
    let bin = root.join("bin");
    let cache = root.join("cache");
    fs::create_dir_all(&bin).unwrap();
    fs::create_dir_all(&cache).unwrap();
    let mut master = -1;
    let mut slave = -1;
    // SAFETY: openpty writes both valid descriptor outputs; optional arguments are null.
    assert_eq!(
        unsafe {
            libc::openpty(
                &raw mut master,
                &raw mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        },
        0
    );
    // SAFETY: openpty returned new owned descriptors.
    let _master = unsafe { std::fs::File::from_raw_fd(master) };
    // SAFETY: openpty returned new owned descriptors.
    let slave = unsafe { std::fs::File::from_raw_fd(slave) };
    let out = private_env(root, &bin, &root.join("pool"))
        .args([
            "exec",
            "--",
            "/bin/sh",
            "-c",
            "test ! -t 0 && test -c /dev/stdin && sleep 0.1",
        ])
        .env("BARGE_WORK_DIR", root)
        .env("BARGE_CACHE_DIR", &cache)
        .env("OXIDE_TIMING", "1")
        .stdin(Stdio::from(slave))
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    let line = stderr
        .lines()
        .find_map(|line| line.strip_prefix("oxide: timing "))
        .unwrap();
    let data: serde_json::Value = serde_json::from_str(line).unwrap();
    let phases = &data["phases_ms"];
    assert!(phases["spawn"].as_f64().unwrap() > 0.0, "{stderr}");
    assert!(phases["child"].as_f64().unwrap() >= 50.0, "{stderr}");
    assert!(phases["group_closure"].as_f64().unwrap() > 0.0, "{stderr}");
}

#[test]
fn in_slot_preserves_inherited_ignored_hangup() {
    let scratch = Scratch::new("cli-papercuts");
    let root = scratch.path();
    let cache = root.join("cache");
    fs::create_dir_all(&cache).unwrap();
    let out = Command::new("/bin/sh")
        .args([
            "-c",
            "trap '' HUP; exec \"$1\" exec -- /bin/sh -c 'kill -HUP $PPID; sleep 0.1'",
            "sh",
        ])
        .arg(super::OXIDE.as_path())
        .env("BARGE_WORK_DIR", root)
        .env("BARGE_CACHE_DIR", &cache)
        .env("OXIDE_COMPILER_CACHE", "off")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}
