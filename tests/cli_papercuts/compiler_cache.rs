use super::{private_env, Scratch};
use std::fmt::Write as _;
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

fn logged_path(root: &Path, value: &str) -> std::path::PathBuf {
    let path = std::path::PathBuf::from(value);
    if path.is_absolute() {
        path
    } else {
        root.join("app").join(path)
    }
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
fn isolated_kache_is_applied() {
    let scratch = Scratch::new("cli-papercuts");
    let root = scratch.path();
    fixture(root);
    let long_tmp = root.join(format!("tmp-{}", "x".repeat(120)));
    fs::create_dir_all(&long_tmp).unwrap();
    let out = run(command(root)
        .arg("check")
        .env("TMPDIR", &long_tmp)
        .env("RUSTC_WRAPPER", "sccache"));
    let log = super::environment_file(&root.join("record"));
    let shim = logged_path(root, &log["RUSTC_WRAPPER"]);
    assert_ne!(shim, root.join("bin/kache"));
    assert_eq!(
        fs::metadata(&shim).unwrap().permissions().mode() & 0o777,
        0o700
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
    let config = fs::read_to_string(logged_path(root, &log["KACHE_CONFIG"])).unwrap();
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
        "daemon_idle_timeout_secs = 1800",
    ] {
        assert!(config.contains(setting), "{setting}: {config}");
    }
    assert_eq!(
        fs::metadata(logged_path(root, &log["KACHE_CONFIG"]))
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
        fs::metadata(logged_path(root, &log["KACHE_RUNTIME_DIR"]))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert!(logged_path(root, &log["KACHE_RUNTIME_DIR"]).starts_with(root));
    assert!(log["KACHE_SOCKET_PATH"].len() < 100);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("cache: kache") && !stderr.contains("unqualified"),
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
fn one_store_shares_one_runtime_across_tmpdirs() {
    let scratch = Scratch::new("cli-papercuts");
    let root = scratch.path();
    fixture(root);
    let record = |name: &str, tmp: &str| {
        let record = root.join(name);
        let tmp = root.join(tmp);
        fs::create_dir_all(&tmp).unwrap();
        run(command(root)
            .arg("check")
            .env("TMPDIR", &tmp)
            .env("RECORD", &record));
        super::environment_file(&record)
    };
    // Two leased commands with different temporary directories use one store,
    // so they must reach one runtime directory, config and socket: otherwise
    // each one self-spawns a daemon that never exits (oxide#437).
    let first = record("record-a", "tmp-a");
    let second = record("record-b", "tmp-b");
    assert_eq!(first["KACHE_CACHE_DIR"], second["KACHE_CACHE_DIR"]);
    for name in ["KACHE_RUNTIME_DIR", "KACHE_CONFIG", "KACHE_SOCKET_PATH"] {
        assert_eq!(first[name], second[name], "{name}");
    }
    assert_eq!(first["RUSTC_WRAPPER"], second["RUSTC_WRAPPER"]);
    assert!(logged_path(root, &first["KACHE_RUNTIME_DIR"]).starts_with(root));
}

#[test]
fn distinct_stores_keep_separate_runtime_state() {
    let scratch = Scratch::new("cli-papercuts");
    let root = scratch.path();
    fixture(root);
    let record = |name: &str, pool: &Path| {
        let record = root.join(name);
        fs::create_dir_all(pool.parent().expect("pool parent")).unwrap();
        run(command(root)
            .arg("check")
            .env("OXIDE_POOL", pool)
            .env("RECORD", &record));
        super::environment_file(&record)
    };
    // The store lives beside the pool, so distinct stores need distinct pool
    // parents.
    let first = record("record-a", &root.join("store-a/pool"));
    let second = record("record-b", &root.join("store-b/pool"));
    assert_ne!(first["KACHE_CACHE_DIR"], second["KACHE_CACHE_DIR"]);
    assert_ne!(first["KACHE_RUNTIME_DIR"], second["KACHE_RUNTIME_DIR"]);
    assert_ne!(first["KACHE_SOCKET_PATH"], second["KACHE_SOCKET_PATH"]);
}

#[test]
fn unsafe_shared_runtime_falls_back_without_failing_the_build() {
    let scratch = Scratch::new("cli-papercuts");
    let root = scratch.path();
    fixture(root);
    run(command(root).arg("check"));
    let log = super::environment_file(&root.join("record"));
    let runtime = logged_path(root, &log["KACHE_RUNTIME_DIR"]);
    // Someone else's directory at the shared runtime path must fail closed:
    // never adopted, and the build still runs without Kache.
    fs::remove_dir_all(&runtime).unwrap();
    fs::create_dir(&runtime).unwrap();
    fs::set_permissions(&runtime, fs::Permissions::from_mode(0o755)).unwrap();
    let output = run(command(root).arg("check").env("RUSTC_WRAPPER", "sccache"));
    assert_eq!(
        super::environment_file(&root.join("record"))["RUSTC_WRAPPER"],
        ""
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("owner-only"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let status = run(command(root).arg("status"));
    assert!(String::from_utf8_lossy(&status.stdout).contains("owner-only"));
}

#[test]
fn config_precedence_and_inherited_kache_settings_fail_closed() {
    let scratch = Scratch::new("cli-papercuts");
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
    assert_ne!(
        super::environment_file(&root.join("record"))["RUSTC_WRAPPER"],
        ""
    );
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

/// A fake Kache that records the environment `daemon start` receives.
fn recording_kache(root: &Path) -> std::path::PathBuf {
    let daemon_record = root.join("daemon-record");
    fs::write(
        root.join("bin/kache"),
        format!(
            "#!/bin/sh\nif [ \"$1\" = daemon ] && [ \"$2\" = start ]; then env > '{}'; fi\nexit 0\n",
            daemon_record.display()
        ),
    )
    .unwrap();
    daemon_record
}

fn set_max_size(root: &Path, text: &str) {
    fs::write(
        root.join("config.toml"),
        format!("[compiler_cache]\nmax_size = {text}\n"),
    )
    .unwrap();
}

/// What one `oxide check` hands Kache: the child's environment, the private
/// config text, the shim text and the environment of the daemon start.
struct Handed {
    env: std::collections::HashMap<String, String>,
    config: String,
    shim: String,
    daemon: std::collections::HashMap<String, String>,
}

fn handed(root: &Path, daemon_record: &Path) -> Handed {
    let _ = fs::remove_file(daemon_record);
    run(command(root).arg("check"));
    let env = super::environment_file(&root.join("record"));
    Handed {
        config: fs::read_to_string(logged_path(root, &env["KACHE_CONFIG"])).unwrap(),
        shim: fs::read_to_string(logged_path(root, &env["RUSTC_WRAPPER"])).unwrap(),
        daemon: super::environment_file(daemon_record),
        env,
    }
}

#[test]
fn a_configured_cache_size_reaches_the_config_the_shim_and_the_daemon_alike() {
    let scratch = Scratch::new("cli-papercuts");
    let root = scratch.path();
    fixture(root);
    let daemon_record = recording_kache(root);

    let unset = handed(root, &daemon_record);
    assert!(!unset.env.contains_key("KACHE_MAX_SIZE"));
    assert!(!unset.daemon.contains_key("KACHE_MAX_SIZE"));
    assert!(!unset.config.contains("local_max_size"), "{}", unset.config);
    assert!(!unset.shim.contains("KACHE_MAX_SIZE"), "{}", unset.shim);

    set_max_size(root, "\"300GiB\"");
    let set = handed(root, &daemon_record);
    assert_eq!(set.env["KACHE_MAX_SIZE"], "300GiB");
    assert_eq!(set.daemon["KACHE_MAX_SIZE"], "300GiB");
    assert!(
        set.config.contains("local_max_size = \"300GiB\"\n"),
        "{}",
        set.config
    );
    // The shim exports it for the compiler and passes it on its own daemon
    // start, so every path that can start a daemon agrees.
    assert!(
        set.shim
            .contains("KACHE_MAX_SIZE=300GiB; export KACHE_MAX_SIZE"),
        "{}",
        set.shim
    );
    assert!(set.shim.contains(" KACHE_MAX_SIZE=300GiB "), "{}", set.shim);
    // A different size is a different private runtime, so a build that still
    // uses the old size keeps its own daemon, config and shim untouched.
    assert_ne!(set.env["KACHE_RUNTIME_DIR"], unset.env["KACHE_RUNTIME_DIR"]);
    assert_ne!(set.env["KACHE_CONFIG"], unset.env["KACHE_CONFIG"]);
    assert_eq!(set.env["KACHE_CACHE_DIR"], unset.env["KACHE_CACHE_DIR"]);

    // One size has one spelling: exact bytes and a decimal-unit size that is
    // not whole GiB are passed as exact bytes, and the same bytes share the
    // runtime however the user wrote them.
    set_max_size(root, "322122547200");
    let bytes = handed(root, &daemon_record);
    assert_eq!(bytes.env["KACHE_MAX_SIZE"], "300GiB");
    assert_eq!(bytes.env["KACHE_RUNTIME_DIR"], set.env["KACHE_RUNTIME_DIR"]);
    set_max_size(root, "\"300GB\"");
    let decimal = handed(root, &daemon_record);
    assert_eq!(decimal.env["KACHE_MAX_SIZE"], "300000000000");
    assert_eq!(decimal.daemon["KACHE_MAX_SIZE"], "300000000000");
    assert_ne!(
        decimal.env["KACHE_RUNTIME_DIR"],
        set.env["KACHE_RUNTIME_DIR"]
    );

    // Removing the setting returns to the original runtime: nothing about an
    // earlier size lingers in it.
    fs::remove_file(root.join("config.toml")).unwrap();
    let again = handed(root, &daemon_record);
    assert_eq!(
        again.env["KACHE_RUNTIME_DIR"],
        unset.env["KACHE_RUNTIME_DIR"]
    );
    assert!(!again.env.contains_key("KACHE_MAX_SIZE"));
}

#[test]
fn an_invalid_cache_size_is_refused_with_a_clear_message() {
    let scratch = Scratch::new("cli-papercuts");
    let root = scratch.path();
    fixture(root);
    for (text, message) in [
        ("0", "must be from 5 GiB to 16 TiB"),
        ("\"4GiB\"", "must be from 5 GiB to 16 TiB"),
        ("\"plenty\"", "is not a byte count"),
    ] {
        set_max_size(root, text);
        let _ = fs::remove_file(root.join("record"));
        let output = command(root).arg("check").output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{text}: {stderr}");
        assert!(
            stderr.contains("[compiler_cache] max_size") && stderr.contains(message),
            "{text}: {stderr}"
        );
        assert!(!root.join("record").exists(), "{text}: cargo must not run");
    }
}

#[test]
fn ambient_kache_size_still_bypasses_kache_when_a_size_is_configured() {
    let scratch = Scratch::new("cli-papercuts");
    let root = scratch.path();
    fixture(root);
    set_max_size(root, "\"300GiB\"");
    let output = run(command(root)
        .arg("check")
        .env("KACHE_MAX_SIZE", "1GiB")
        .env("RUSTC_WRAPPER", "sccache"));
    let log = super::environment_file(&root.join("record"));
    assert_eq!(log["RUSTC_WRAPPER"], "");
    assert_ne!(
        log["KACHE_MAX_SIZE"], "300GiB",
        "Oxide's size is not applied"
    );
    assert!(String::from_utf8_lossy(&output.stderr).contains("KACHE_MAX_SIZE"));
}

#[test]
fn status_names_the_cache_size_limit_and_where_it_comes_from() {
    let scratch = Scratch::new("cli-papercuts");
    let root = scratch.path();
    fixture(root);
    let config = root.join("config.toml");
    let json = |root: &Path| -> serde_json::Value {
        let output = run(command(root).args(["status", "--json"]));
        serde_json::from_slice(&output.stdout).unwrap()
    };
    let text = |root: &Path| {
        String::from_utf8_lossy(&run(command(root).arg("status")).stdout).into_owned()
    };

    let unset_text = text(root);
    assert!(
        unset_text.contains("store size limit: Kache's default of 5% of the volume"),
        "{unset_text}"
    );
    let unset = json(root);
    assert_eq!(unset["schema"], "oxide.status/1");
    assert!(unset.get("internal").is_some() && unset.get("removable").is_some());
    assert_eq!(unset["compiler_cache"]["mode"], "auto");
    assert_eq!(unset["compiler_cache"]["state"], "kache");
    assert_eq!(
        unset["compiler_cache"]["limit"]["bytes"],
        serde_json::Value::Null
    );
    assert_eq!(unset["compiler_cache"]["limit"]["source"], "kache-default");

    set_max_size(root, "\"300GiB\"");
    let set_text = text(root);
    assert!(
        set_text.contains(&format!(
            "store size limit: 300GiB (from [compiler_cache] max_size in {})",
            config.display()
        )),
        "{set_text}"
    );
    let set = json(root);
    assert_eq!(set["compiler_cache"]["limit"]["bytes"], 300_u64 << 30);
    assert_eq!(set["compiler_cache"]["limit"]["source"], "config");
    assert_eq!(
        set["compiler_cache"]["store"],
        root.join("oxide-kache-cache-v1").to_str().unwrap()
    );
    // The documents differ only by the new member.
    for key in ["schema", "internal", "removable"] {
        assert_eq!(unset[key], set[key], "{key}");
    }

    // Off means no limit applies, whatever the file says.
    let off = run(command(root)
        .args(["status", "--json"])
        .env("OXIDE_COMPILER_CACHE", "off"));
    let off: serde_json::Value = serde_json::from_slice(&off.stdout).unwrap();
    assert_eq!(off["compiler_cache"]["mode"], "off");
    assert_eq!(off["compiler_cache"]["limit"], serde_json::Value::Null);
    assert_eq!(off["compiler_cache"]["state"], "disabled (config/env)");
}

#[test]
fn barge_runs_keep_their_limit_whatever_the_user_config_says() {
    let scratch = Scratch::new("cli-papercuts");
    let root = scratch.path();
    fixture(root);
    set_max_size(root, "\"300GiB\"");
    let shared = root.join("shared");
    let cache = root.join("cache-1");
    let run_scratch = root.join("1");
    for dir in [&shared, &cache, &run_scratch] {
        fs::create_dir_all(dir).unwrap();
    }
    let record = root.join("record-1");
    run_in_slot(root, &shared, &cache, &run_scratch, &record);
    let env = super::environment_file(&record);
    assert_eq!(env["KACHE_MAX_SIZE"], "12GiB");
    let config = fs::read_to_string(logged_path(root, &env["KACHE_CONFIG"])).unwrap();
    assert!(config.contains("local_max_size = \"12GiB\""), "{config}");
    assert!(!config.contains("300GiB"), "{config}");
}

#[test]
fn unsafe_private_state_falls_back_without_failing_the_build() {
    let scratch = Scratch::new("cli-papercuts");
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
    let scratch = Scratch::new("cli-papercuts");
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

#[test]
fn cargo_forced_kache_settings_cannot_escape_the_shim() {
    let scratch = Scratch::new("cli-papercuts");
    let root = scratch.path();
    fixture(root);
    fs::remove_file(root.join("bin/cargo")).unwrap();
    fs::create_dir(root.join("app/src")).unwrap();
    fs::write(root.join("app/src/lib.rs"), "pub fn probe() {}\n").unwrap();
    fs::create_dir(root.join("app/.cargo")).unwrap();
    let mut config = String::from("[env]\n");
    for name in MUTATORS.into_iter().chain([
        "KACHE_CONFIG",
        "KACHE_CACHE_DIR",
        "KACHE_RUNTIME_DIR",
        "KACHE_SOCKET_PATH",
        "KACHE_LOCAL_ONLY",
        "KACHE_HOST_CONFIG",
        "KACHE_TRUST_DOMAIN",
    ]) {
        let _ = writeln!(config, "{name} = {{ value = 'forced', force = true }}");
    }
    fs::write(root.join("app/.cargo/config.toml"), config).unwrap();
    let kache = root.join("bin/kache");
    fs::write(
        &kache,
        "#!/bin/sh\nif [ \"$1\" = daemon ] && [ \"$2\" = start ]; then exit 0; fi\nenv > \"$RECORD\"\nexec \"$@\"\n",
    )
    .unwrap();
    fs::set_permissions(kache, fs::Permissions::from_mode(0o755)).unwrap();
    for args in [
        &["check", "--offline"][..],
        &["exec", "--", "cargo", "check", "--offline"],
    ] {
        let _ = fs::remove_file(root.join("record"));
        // Force a compiler invocation for the second command too.
        fs::write(
            root.join("app/src/lib.rs"),
            format!("pub fn probe() {{ /* {} */ }}\n", args[0]),
        )
        .unwrap();
        let rustup_home = std::env::var_os("RUSTUP_HOME").map_or_else(
            || std::path::PathBuf::from(std::env::var_os("HOME").unwrap()).join(".rustup"),
            std::path::PathBuf::from,
        );
        let out = run(command(root)
            .args(args)
            .env("RUSTUP_HOME", rustup_home)
            .env("RUSTUP_TOOLCHAIN", "1.100.0")
            .env("RUSTUP_AUTO_INSTALL", "0"));
        let env = super::environment_file(&root.join("record"));
        for name in MUTATORS {
            assert_eq!(env[name], "0", "{name}");
        }
        assert!(!env.contains_key("KACHE_HOST_CONFIG"));
        assert!(!env.contains_key("KACHE_TRUST_DOMAIN"));
        assert_eq!(env["KACHE_LOCAL_ONLY"], "1");
        assert_eq!(
            env["KACHE_CACHE_DIR"],
            root.join("oxide-kache-cache-v1").to_str().unwrap()
        );
        for name in ["KACHE_CONFIG", "KACHE_RUNTIME_DIR", "KACHE_SOCKET_PATH"] {
            assert_ne!(env[name], "forced", "{name}");
        }
        assert!(String::from_utf8_lossy(&out.stderr).contains("cache: kache"));
    }
}

#[test]
fn barge_kache_overrides_cargo_forced_settings_and_caps_the_store() {
    let scratch = Scratch::new("cli-papercuts");
    let root = scratch.path();
    fixture(root);
    fs::remove_file(root.join("bin/cargo")).unwrap();
    fs::create_dir_all(root.join("app/src")).unwrap();
    fs::write(root.join("app/src/lib.rs"), "pub fn probe() {}\n").unwrap();
    fs::create_dir_all(root.join("app/.cargo")).unwrap();
    let shared = root.join("shared");
    let cache = root.join("barge-cache");
    fs::create_dir_all(&shared).unwrap();
    fs::create_dir_all(&cache).unwrap();
    let mut config = String::from("[env]\n");
    for name in MUTATORS.into_iter().chain([
        "KACHE_CONFIG",
        "KACHE_CACHE_DIR",
        "KACHE_RUNTIME_DIR",
        "KACHE_SOCKET_PATH",
        "KACHE_LOCAL_ONLY",
        "KACHE_HOST_CONFIG",
        "KACHE_TRUST_DOMAIN",
        "KACHE_MAX_SIZE",
    ]) {
        let _ = writeln!(config, "{name} = {{ value = 'forced', force = true }}");
    }
    fs::write(root.join("app/.cargo/config.toml"), config).unwrap();
    let kache = root.join("bin/kache");
    fs::write(
        &kache,
        "#!/bin/sh\nif [ \"$1\" = daemon ] && [ \"$2\" = start ]; then exit 0; fi\nenv > \"$RECORD\"\nexec \"$@\"\n",
    )
    .unwrap();
    fs::set_permissions(kache, fs::Permissions::from_mode(0o755)).unwrap();
    for args in [
        &["check", "--offline"][..],
        &["exec", "--", "cargo", "check", "--offline"][..],
    ] {
        let _ = fs::remove_file(root.join("record"));
        fs::write(
            root.join("app/src/lib.rs"),
            format!("pub fn probe() {{ /* {} */ }}\n", args[0]),
        )
        .unwrap();
        let rustup_home = std::env::var_os("RUSTUP_HOME").map_or_else(
            || std::path::PathBuf::from(std::env::var_os("HOME").unwrap()).join(".rustup"),
            std::path::PathBuf::from,
        );
        let out = run(command(root)
            .args(args)
            .env("TMPDIR", root.parent().unwrap())
            .env("BARGE_WORK_DIR", root.join("work"))
            .env("BARGE_CACHE_DIR", &cache)
            .env("BARGE_SHARED_CACHE_DIR", &shared)
            .env("RUSTUP_HOME", rustup_home)
            .env("RUSTUP_TOOLCHAIN", "1.100.0")
            .env("RUSTUP_AUTO_INSTALL", "0"));
        assert!(
            root.join("record").is_file(),
            "Kache was not invoked for {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let env = super::environment_file(&root.join("record"));
        for name in MUTATORS {
            assert_eq!(env[name], "0", "{name}");
        }
        assert!(!env.contains_key("KACHE_HOST_CONFIG"));
        assert!(!env.contains_key("KACHE_TRUST_DOMAIN"));
        assert_eq!(env["KACHE_LOCAL_ONLY"], "1");
        assert_eq!(env["KACHE_MAX_SIZE"], "12GiB");
        assert_eq!(
            env["KACHE_CACHE_DIR"],
            shared.join("kache").to_str().unwrap()
        );
        for name in ["KACHE_CONFIG", "KACHE_RUNTIME_DIR", "KACHE_SOCKET_PATH"] {
            assert_ne!(env[name], "forced", "{name}");
        }
        let config = fs::read_to_string(logged_path(root, &env["KACHE_CONFIG"])).unwrap();
        assert!(config.contains("local_max_size = \"12GiB\""), "{config}");
        assert!(
            config.contains("daemon_idle_timeout_secs = 1800"),
            "{config}"
        );
        assert!(
            config.contains(&format!(
                "local_store = {:?}",
                shared.join("kache").to_str().unwrap()
            )),
            "{config}"
        );
        assert!(String::from_utf8_lossy(&out.stderr).contains("cache: kache"));
    }
}

#[test]
fn barge_runs_share_the_store_and_only_isolated_runs_keep_their_own_runtime() {
    let scratch = Scratch::new("cli-papercuts");
    let root = scratch.path();
    fixture(root);
    let shared = root.join("shared");
    fs::create_dir_all(&shared).unwrap();
    let record = |run: &str| {
        // Short names: on Linux the socket lives in the run's scratch.
        let run_scratch = root.join(run);
        let cache = root.join(format!("cache-{run}"));
        fs::create_dir_all(&run_scratch).unwrap();
        fs::create_dir_all(&cache).unwrap();
        let record = root.join(format!("record-{run}"));
        run_in_slot(root, &shared, &cache, &run_scratch, &record);
        super::environment_file(&record)
    };
    let first = record("1");
    let second = record("2");
    let store = shared.join("kache");
    for log in [&first, &second] {
        assert_ne!(log["RUSTC_WRAPPER"], "");
        assert_eq!(log["KACHE_CACHE_DIR"], store.to_str().unwrap());
        assert_eq!(log["KACHE_MAX_SIZE"], "12GiB");
    }
    let runtime = |log: &std::collections::HashMap<String, String>| {
        logged_path(root, &log["KACHE_RUNTIME_DIR"])
    };
    let fits = root.join("1/kache/k.sock").as_os_str().len() < 100;
    if cfg!(target_os = "linux") && fits {
        assert_eq!(runtime(&first), root.join("1/kache"));
        assert_eq!(runtime(&second), root.join("2/kache"));
    } else {
        assert_eq!(runtime(&first), runtime(&second));
        assert!(!root.join("1/kache").exists());
    }
}

fn run_in_slot(root: &Path, shared: &Path, cache: &Path, scratch: &Path, record: &Path) {
    run(command(root)
        .arg("check")
        .env("BARGE_WORK_DIR", root.join("work"))
        .env("BARGE_CACHE_DIR", cache)
        .env("BARGE_SHARED_CACHE_DIR", shared)
        .env("BARGE_SCRATCH_DIR", scratch)
        .env("RECORD", record));
}

#[test]
fn incomplete_kache_response_prints_retry_hint_after_the_summary() {
    let scratch = Scratch::new("cli-papercuts");
    let root = scratch.path();
    fixture(root);
    // Real Cargo so the shim actually wraps a compiler; the fake Kache fails
    // the way the daemon does when it drops a response (oxide#494).
    fs::remove_file(root.join("bin/cargo")).unwrap();
    fs::create_dir_all(root.join("app/src")).unwrap();
    fs::write(root.join("app/src/lib.rs"), "pub fn probe() {}\n").unwrap();
    fs::write(
        root.join("bin/kache"),
        "#!/bin/sh\nif [ \"$1\" = daemon ] && [ \"$2\" = start ]; then exit 0; fi\necho 'kache: incomplete compiler execution response' >&2\nexit 1\n",
    )
    .unwrap();
    let rustup_home = std::env::var_os("RUSTUP_HOME").map_or_else(
        || std::path::PathBuf::from(std::env::var_os("HOME").unwrap()).join(".rustup"),
        std::path::PathBuf::from,
    );
    let out = command(root)
        .args(["check", "--offline"])
        .env("RUSTUP_HOME", rustup_home)
        .env("RUSTUP_TOOLCHAIN", "1.100.0")
        .env("RUSTUP_AUTO_INSTALL", "0")
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("incomplete compiler execution response"),
        "{stderr}"
    );
    let lines: Vec<&str> = stderr.lines().collect();
    let summary = lines
        .iter()
        .position(|line| line.starts_with("oxide:") && line.contains("slot "))
        .expect("a post-build summary: {stderr}");
    let hint = lines
        .iter()
        .position(|line| line.contains("compiler cache daemon dropped a response"))
        .expect("the daemon hint: {stderr}");
    assert!(hint > summary, "the hint follows the summary: {stderr}");
    let line = lines[hint];
    assert!(
        line.starts_with("oxide:")
            && line.contains("retrying the command usually passes")
            && line.contains("OXIDE_COMPILER_CACHE=off"),
        "{line}"
    );
}

#[test]
fn failing_kache_without_the_daemon_message_prints_no_hint() {
    let scratch = Scratch::new("cli-papercuts");
    let root = scratch.path();
    fixture(root);
    fs::remove_file(root.join("bin/cargo")).unwrap();
    fs::create_dir_all(root.join("app/src")).unwrap();
    fs::write(root.join("app/src/lib.rs"), "pub fn probe() {}\n").unwrap();
    fs::write(
        root.join("bin/kache"),
        "#!/bin/sh\nif [ \"$1\" = daemon ] && [ \"$2\" = start ]; then exit 0; fi\necho 'some other compiler failure' >&2\nexit 1\n",
    )
    .unwrap();
    let rustup_home = std::env::var_os("RUSTUP_HOME").map_or_else(
        || std::path::PathBuf::from(std::env::var_os("HOME").unwrap()).join(".rustup"),
        std::path::PathBuf::from,
    );
    let out = command(root)
        .args(["check", "--offline"])
        .env("RUSTUP_HOME", rustup_home)
        .env("RUSTUP_TOOLCHAIN", "1.100.0")
        .env("RUSTUP_AUTO_INSTALL", "0")
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("compiler cache daemon dropped a response"),
        "{stderr}"
    );
}

#[test]
fn nested_oxide_exec_preserves_managed_kache_and_rejects_foreign_options() {
    let scratch = Scratch::new("cli-papercuts");
    let root = scratch.path();
    fixture(root);
    let output = run(command(root)
        .args(["exec", "--"])
        .arg(super::OXIDE.as_path())
        .arg("check"));
    let log = super::environment_file(&root.join("record"));
    assert_ne!(log["RUSTC_WRAPPER"], "");
    assert_eq!(log["KACHE_LOCAL_ONLY"], "1");
    assert!(!String::from_utf8_lossy(&output.stderr).contains("disabled (inherited"));

    let output = run(command(root)
        .args(["exec", "--", "env", "KACHE_FOREIGN=1"])
        .arg(super::OXIDE.as_path())
        .arg("check"));
    let log = super::environment_file(&root.join("record"));
    assert_eq!(log["RUSTC_WRAPPER"], "");
    assert!(String::from_utf8_lossy(&output.stderr).contains("disabled (inherited"));
}
