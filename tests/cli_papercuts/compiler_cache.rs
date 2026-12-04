use super::{private_env, Scratch};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};

const MUTATORS: [&str; 7] = [
    "KACHE_AUTO_CLEAN_ORPHANED_TARGETS",
    "KACHE_AUTO_SHARE_TARGET_FILES",
    "KACHE_AUTO_CLEAN_UNUSED_UNITS_DAYS",
    "KACHE_AUTO_CLEAN_OUTDATED_UNITS",
    "KACHE_AUTO_CLEAN_IDLE_TARGETS_DAYS",
    "KACHE_AUTO_RECOVER_TARGETS",
    "KACHE_SEED_NEW_TARGETS",
];

fn fixture(root: &Path) {
    fs::create_dir_all(root.join("app")).unwrap();
    fs::create_dir_all(root.join("bin")).unwrap();
    fs::write(
        root.join("app/Cargo.toml"),
        "[package]\nname='cache-test'\nversion='0.1.0'\n",
    )
    .unwrap();
    for (name, content) in [
        ("cargo", "#!/bin/sh\ncase \"$1\" in\nlocate-project) echo \"$PWD/Cargo.toml\";;\ncheck) env > \"$RECORD\";;\nesac\n"),
        ("kache", "#!/bin/sh\nexit 0\n"),
    ] {
        let path = root.join("bin").join(name);
        fs::write(&path, content).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }
}

fn command(root: &Path) -> Command {
    let mut cmd = private_env(root, &root.join("bin"), &root.join("pool"));
    cmd.current_dir(root.join("app"))
        .env("OXIDE_TASK_SCRATCH_ROOT", root)
        .env("TMPDIR", root.parent().unwrap())
        .env("RECORD", root.join("record"));
    cmd
}

fn run(cmd: &mut Command) -> Output {
    let output = cmd.output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

#[test]
fn isolated_kache_is_applied_and_skips_seeding() {
    let scratch = Scratch::new();
    let root = scratch.path();
    fixture(root);
    let out = run(command(root).arg("check").env("RUSTC_WRAPPER", "sccache"));
    let log = super::environment_file(&root.join("record"));
    assert_eq!(
        log["RUSTC_WRAPPER"],
        root.join("bin/kache")
            .canonicalize()
            .unwrap()
            .to_str()
            .unwrap()
    );
    assert_eq!(
        log["KACHE_CACHE_DIR"],
        root.join("oxide-kache-cache-v1").to_str().unwrap()
    );
    assert_eq!(log["KACHE_LOCAL_ONLY"], "1");
    assert_eq!(log["KACHE_HOST_CONFIG"], "");
    for name in MUTATORS {
        assert_eq!(log[name], "0", "{name}");
    }
    let config = fs::read_to_string(&log["KACHE_CONFIG"]).unwrap();
    for setting in [
        "auto_clean_orphaned_targets = false",
        "auto_share_target_files = false",
        "auto_clean_unused_units_days = 0",
        "auto_clean_outdated_units = false",
        "auto_clean_idle_targets_days = 0",
        "auto_recover_targets = false",
        "seed_new_targets = false",
        "local_only = true",
        "ignore_env = false",
    ] {
        assert!(config.contains(setting), "{setting}: {config}");
    }
    assert_eq!(
        fs::metadata(&log["KACHE_CONFIG"])
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert_eq!(
        fs::metadata(&log["KACHE_CACHE_DIR"])
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert_eq!(
        fs::metadata(&log["KACHE_RUNTIME_DIR"])
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("seeding skipped: kache active"), "{stderr}");
    assert!(
        stderr.contains("compiler cache: kache") && !stderr.contains("unqualified"),
        "{stderr}"
    );
    let status = run(command(root).arg("status"));
    let status = String::from_utf8_lossy(&status.stdout);
    assert!(
        status.contains("compiler cache: kache") && !status.contains("unqualified"),
        "{status}"
    );
}

#[test]
fn config_precedence_and_inherited_kache_settings_fail_closed() {
    let scratch = Scratch::new();
    let root = scratch.path();
    fixture(root);
    let config = root.join("config.toml");
    fs::write(&config, "[compiler_cache]\nmode = 'off'\n").unwrap();
    run(command(root).arg("check").env("RUSTC_WRAPPER", "sccache"));
    assert_eq!(
        super::environment_file(&root.join("record"))["RUSTC_WRAPPER"],
        ""
    );
    run(command(root)
        .arg("check")
        .env("OXIDE_COMPILER_CACHE", "auto"));
    assert!(!super::environment_file(&root.join("record"))["RUSTC_WRAPPER"].is_empty());
    fs::write(&config, "[compiler_cache]\nmode = 'auto'\n").unwrap();
    run(command(root)
        .arg("check")
        .env("OXIDE_COMPILER_CACHE", "off"));
    assert_eq!(
        super::environment_file(&root.join("record"))["RUSTC_WRAPPER"],
        ""
    );
    for name in [
        "KACHE_CONFIG",
        "KACHE_HOST_CONFIG",
        "KACHE_SOCKET_PATH",
        "KACHE_RUNTIME_DIR",
        "KACHE_CACHE_DIR",
    ] {
        let output = run(command(root)
            .arg("check")
            .env(name, "external")
            .env("RUSTC_WRAPPER", "sccache"));
        assert_eq!(
            super::environment_file(&root.join("record"))["RUSTC_WRAPPER"],
            "",
            "{name}"
        );
        assert!(String::from_utf8_lossy(&output.stderr).contains(name));
        let status = run(command(root).arg("status").env(name, "external"));
        assert!(String::from_utf8_lossy(&status.stdout).contains(name));
    }
}

#[test]
fn unsafe_private_state_falls_back_without_failing_the_build() {
    let scratch = Scratch::new();
    let root = scratch.path();
    fixture(root);
    fs::create_dir(root.join("oxide-kache-cache-v1")).unwrap();
    fs::set_permissions(
        root.join("oxide-kache-cache-v1"),
        fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    let output = run(command(root).arg("check").env("RUSTC_WRAPPER", "sccache"));
    assert_eq!(
        super::environment_file(&root.join("record"))["RUSTC_WRAPPER"],
        ""
    );
    assert!(String::from_utf8_lossy(&output.stderr).contains("owner-only"));
    let status = run(command(root).arg("status"));
    assert!(String::from_utf8_lossy(&status.stdout).contains("owner-only"));
}

#[test]
fn absent_kache_bypasses_inherited_wrapper() {
    let scratch = Scratch::new();
    let root = scratch.path();
    fixture(root);
    fs::remove_file(root.join("bin/kache")).unwrap();
    let rustc = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|dir| dir.join("rustc"))
        .find(|path| path.is_file())
        .unwrap();
    run(command(root)
        .arg("check")
        .env(
            "PATH",
            format!("{}:/usr/bin:/bin", root.join("bin").display()),
        )
        .env("RUSTC", rustc)
        .env("RUSTC_WRAPPER", "sccache"));
    assert_eq!(
        super::environment_file(&root.join("record"))["RUSTC_WRAPPER"],
        ""
    );
}
