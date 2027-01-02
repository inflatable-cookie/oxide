use super::*;
use crate::test_fixture::TempDir;
use std::fs::{self, OpenOptions};
use std::os::unix::fs::{symlink, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};

fn old() -> SystemTime {
    SystemTime::now() - Duration::from_hours(5)
}

fn age(path: &Path) {
    if path.is_dir() {
        for entry in fs::read_dir(path).unwrap() {
            let entry = entry.unwrap();
            if !entry.file_type().unwrap().is_symlink() {
                age(&entry.path());
            }
        }
    }
    File::open(path).unwrap().set_modified(old()).unwrap();
}

fn unit(root: &Path, digit: char) -> PathBuf {
    let unit = root.join(digit.to_string().repeat(64));
    let session = unit.join("rustc/probe-12/s-123-456-789");
    fs::create_dir_all(&session).unwrap();
    // Everything rustc 1.100.0 leaves in a library's finished session.
    for file in [
        "dep-graph.bin",
        "metadata.rmeta",
        "query-cache.bin",
        "work-products.bin",
        "6nnrcjesyduqm1g10tm8e31pd.o",
    ] {
        fs::write(session.join(file), b"graph").unwrap();
    }
    fs::write(unit.join("unit.lock"), "").unwrap();
    fs::write(unit.join("worktree-seed-v1"), "a".repeat(64)).unwrap();
    age(&unit);
    unit
}

fn version_program(root: &Path) -> PathBuf {
    let program = root.join("kache");
    fs::write(&program, "#!/bin/sh\nprintf 'kache 2.5.0\\n'\n").unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
    program
}

fn sweep_for(root: &Path) -> (SafeDir, Sweep) {
    let euid = crate::process::effective_uid();
    let (version, dev) = open_verified_dir(root, euid).unwrap();
    (
        version,
        Sweep {
            budget: WalkBudget::new(Limits::production(Duration::from_secs(10))),
            euid,
            dev,
            cutoff: SystemTime::now() - IDLE,
            max_deletions: 64,
            deleted: 0,
        },
    )
}

#[test]
fn leaves_locked_recent_and_unknown_graphs_and_keeps_the_lock_inode() {
    let fixture = TempDir::new("kache-graph").unwrap();
    let root = fixture.path().join("debug/incremental.kache-auto/v2");
    let stale = unit(&root, '1');
    let busy = unit(&root, '2');
    let current = unit(&root, '3');
    let unfamiliar = unit(&root, '4');
    let invalid_state = unit(&root, '5');
    let recorded = unit(&root, '6');
    let inode = fs::metadata(stale.join("unit.lock")).unwrap().ino();

    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .open(busy.join("unit.lock"))
        .unwrap();
    lock.try_lock().unwrap();
    let _lock = UnitLock(lock);
    File::open(&current)
        .unwrap()
        .set_modified(SystemTime::now())
        .unwrap();
    symlink(stale.join("rustc"), unfamiliar.join("rustc/link")).unwrap();
    age(&unfamiliar);
    fs::write(invalid_state.join("state.json"), r#"{"schema":2}"#).unwrap();
    age(&invalid_state);
    fs::write(
        recorded.join("state.json"),
        serde_json::json!({
            "schema": 1,
            "unit_key": "6".repeat(64),
            "phase": "active",
            "observation": {
                "cache_key": "a".repeat(64), "stable": "b".repeat(64),
                "sources_externs": "c".repeat(64), "at_secs": 0
            },
            "active_leases": 0,
            "last_used_secs": SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs(),
            "in_flight": false
        })
        .to_string(),
    )
    .unwrap();
    age(&recorded);

    let (version, mut sweep) = sweep_for(&root);
    for (path, removes) in [
        (&stale, true),
        (&busy, false),
        (&current, false),
        (&unfamiliar, false),
        (&invalid_state, false),
        (&recorded, false),
    ] {
        let key = path.file_name().unwrap().to_str().unwrap();
        assert_eq!(
            sweep
                .trim(&version, &CString::new(key).unwrap(), key)
                .is_some(),
            removes
        );
        assert_eq!(path.join("rustc").is_dir(), !removes);
    }
    assert!(!stale.join("worktree-seed-v1").exists());
    assert_eq!(fs::metadata(stale.join("unit.lock")).unwrap().ino(), inode);
    assert!(unfamiliar.join("rustc/link").is_symlink());
}

#[test]
fn resumes_a_bounded_scan_after_the_previous_graph() {
    let fixture = TempDir::new("kache-cursor").unwrap();
    let build = fixture.path().join("build");
    let root = build.join("debug/incremental.kache-auto/v2");
    let first = unit(&root, '1');
    let second = unit(&root, '2');
    let mut limits = Limits::production(Duration::from_secs(1));
    limits.max_deletions = 1;

    // The production deadline can be consumed by host scheduling. Retry only
    // the incomplete closeout while keeping the same cursor and test fixture.
    for _ in 0..8 {
        prune(&build, SystemTime::now(), limits);
        if !first.join("rustc").exists() {
            break;
        }
    }
    assert!(!first.join("rustc").exists());
    assert!(second.join("rustc").exists());
    assert!(build.join(CURSOR).is_file());

    for _ in 0..8 {
        prune(&build, SystemTime::now(), limits);
        if !second.join("rustc").exists() {
            break;
        }
    }
    assert!(!second.join("rustc").exists());
    assert!(!build.join(CURSOR).exists());
}

#[test]
fn resumes_an_interrupted_unlink_without_touching_the_live_graph() {
    let fixture = TempDir::new("kache-detached").unwrap();
    let root = fixture.path();
    let unit = unit(root, 'a');
    let retired = unit.join("rustc.oxide-retired");
    fs::rename(unit.join("rustc"), &retired).unwrap();
    fs::remove_file(retired.join("probe-12/s-123-456-789/dep-graph.bin")).unwrap();
    fs::create_dir(unit.join("rustc")).unwrap();

    let (version, mut sweep) = sweep_for(root);
    let key = unit.file_name().unwrap().to_str().unwrap();
    assert!(sweep
        .trim(&version, &CString::new(key).unwrap(), key)
        .is_some());
    assert!(unit.join("rustc").is_dir());
    assert!(!retired.exists());
    assert!(unit.join("unit.lock").is_file());
}

#[test]
fn closeout_requires_a_clean_build_and_the_exclusive_slot_hold() {
    let (root, store, key) = crate::store::tests::private_lease_fixture();
    let first = crate::store::tests::acquire_fixture_lease(&store, &key);
    let graph_root = first.build_dir.join("debug/incremental.kache-auto/v2");
    let graph = unit(&graph_root, '1');
    let program = version_program(&root);
    let input = Some(SystemTime::now());

    assert!(crate::cargo_prune::prepare_kache(&first, &program).is_none());
    crate::cargo_prune::finish(&first, store.control(), None, true, input, None);
    assert!(graph.join("rustc").exists(), "cold closeout");

    store.release(first, None).unwrap();
    let mut warm = crate::store::tests::acquire_fixture_lease(&store, &key);
    assert!(warm.reused);
    crate::cargo_prune::finish(&warm, store.control(), None, false, input, None);
    assert!(graph.join("rustc").exists(), "failed build");

    for _ in 0..8 {
        let build_started = crate::cargo_prune::prepare_kache(&warm, &program);
        crate::cargo_prune::finish(&warm, store.control(), None, true, build_started, None);
        if !graph.join("rustc").exists() {
            break;
        }
    }
    assert!(!graph.join("rustc").exists(), "clean build with the hold");
    let graph = unit(&graph_root, '2');

    warm.drop_hold_for_tests();
    let other = crate::store::tests::acquire_fixture_lease(&store, &key);
    assert_ne!(
        other.slot_id, warm.slot_id,
        "the live lease record stays busy"
    );
    crate::cargo_prune::finish(&warm, store.control(), None, true, input, None);
    assert!(graph.join("rustc").exists(), "no exclusive hold");

    drop(other);
    drop(warm);
    drop(store);
    fs::remove_dir_all(root).unwrap();
}

struct KacheFixture {
    root: tempfile::TempDir,
    program: PathBuf,
}

impl KacheFixture {
    fn new() -> Option<Self> {
        let path = std::env::var_os("PATH")?;
        let program = std::env::split_paths(&path)
            .map(|dir| dir.join("kache"))
            .find(|file| file.is_file())?;
        let version = Command::new(&program).arg("--version").output().ok()?;
        if version.stdout != b"kache 2.5.0\n" {
            return None;
        }
        let root = tempfile::Builder::new()
            .prefix("kg")
            .tempdir_in(crate::test_fixture::temp_dir())
            .unwrap();
        fs::create_dir(root.path().join("r")).unwrap();
        Some(Self { root, program })
    }

    fn command(&self, program: &Path) -> Command {
        let root = self.root.path();
        let mut command = Command::new(program);
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("KACHE_") {
                command.env_remove(name);
            }
        }
        command
            .env("KACHE_CONFIG", root.join("absent.toml"))
            .env("KACHE_HOST_CONFIG", "")
            .env("KACHE_CACHE_DIR", root.join("c"))
            .env("KACHE_RUNTIME_DIR", root.join("r"))
            .env("KACHE_SOCKET_PATH", root.join("r/k.sock"))
            .env("KACHE_LOCAL_ONLY", "1")
            .env("KACHE_AUTO_CLEAN_ORPHANED_TARGETS", "0")
            .env("KACHE_AUTO_CLEAN_UNUSED_UNITS_DAYS", "0")
            .env("KACHE_SEED_NEW_TARGETS", "0");
        command
    }

    fn build(&self, checkout: &Path, slot: &Path, donor: Option<&Path>) -> Command {
        let mut command = self.command(Path::new("cargo"));
        command
            .current_dir(checkout)
            .args(["build", "--offline", "--quiet"])
            .env("RUSTUP_TOOLCHAIN", "1.100.0")
            .env("CARGO_TARGET_DIR", slot)
            .env("CARGO_BUILD_BUILD_DIR", slot)
            .env("CARGO_INCREMENTAL", "1")
            .env("RUSTC_WRAPPER", &self.program)
            .env_remove("RUSTC_WORKSPACE_WRAPPER")
            .env_remove("CARGO_ENCODED_RUSTFLAGS")
            .env("RUSTC_BOOTSTRAP", "1")
            .env("RUSTFLAGS", "-Zremap-cwd-prefix=/src")
            .env("KACHE_INCREMENTAL_CRATES", "probe")
            .env("KACHE_ADAPTIVE_INCREMENTAL", "0")
            .env("KACHE_UNSTABLE", "true");
        if let Some(donor) = donor {
            command.env("KACHE_INCREMENTAL_SEED_FROM", donor);
        }
        command
    }
}

impl Drop for KacheFixture {
    fn drop(&mut self) {
        let _ = self
            .command(&self.program)
            .args(["daemon", "stop"])
            .output();
    }
}

fn source(checkout: &Path, value: u32) {
    fs::create_dir_all(checkout.join("src")).unwrap();
    fs::write(
        checkout.join("Cargo.toml"),
        "[package]\nname='probe'\nversion='0.1.0'\nedition='2024'\n[workspace]\n",
    )
    .unwrap();
    fs::write(
        checkout.join("src/main.rs"),
        format!("fn main() {{ println!(\"{{}}\", {value}); }}\n"),
    )
    .unwrap();
}

fn binary(slot: &Path, value: &str) {
    let output = Command::new(slot.join("debug/probe")).output().unwrap();
    assert!(output.status.success());
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), value);
}

fn build(command: &mut Command) {
    let result = command.output().unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
}

#[test]
fn real_seed_survives_concurrent_closeout_and_an_edit_rebuilds_after_trimming() {
    let Some(fixture) = KacheFixture::new() else {
        eprintln!("Kache 2.5.0 is unavailable");
        return;
    };
    let root = fs::canonicalize(fixture.root.path()).unwrap();
    let donor = root.join("donor");
    let receiver = root.join("receiver");
    // Kache normalizes output operands relative to each compiler's checkout.
    // Use the same relative placement so these distinct slots can seed.
    let donor_slot = donor.join("slot");
    let receiver_slot = receiver.join("slot");
    let donor_profile = donor_slot.join("debug");
    let donor_version = donor_profile.join("incremental.kache-auto/v2");
    source(&donor, 11);
    source(&receiver, 22);
    build(&mut fixture.build(&donor, &donor_slot, None));
    binary(&donor_slot, "11");

    let graph = fs::read_dir(&donor_version)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|unit| unit.join("worktree-seed-v1").is_file())
        .expect("a real Kache donor");
    let crate_dir = fs::read_dir(graph.join("rustc"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let session = fs::read_dir(&crate_dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.is_dir())
        .unwrap();
    // Stretch the copy window with ordinary work product names. The empty
    // files consume directory entries only and keep the fixture small.
    for index in 0..8_000 {
        File::create(session.join(format!("extra{index}.o"))).unwrap();
    }
    age(&graph);

    let mut child = fixture
        .build(&receiver, &receiver_slot, Some(&donor_profile))
        .process_group(0)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let receiving = receiver_slot.join("debug/incremental.kache-auto/v2");
    let deadline = Instant::now() + Duration::from_secs(20);
    let copying = loop {
        if fs::read_dir(&receiving)
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .any(|unit| {
                fs::read_dir(unit.path())
                    .into_iter()
                    .flatten()
                    .filter_map(Result::ok)
                    .any(|entry| {
                        entry.file_type().is_ok_and(|kind| kind.is_dir())
                            && entry
                                .file_name()
                                .to_string_lossy()
                                .starts_with("worktree-seed-")
                    })
            })
        {
            break true;
        }
        if child.try_wait().unwrap().is_some() {
            break false;
        }
        if Instant::now() >= deadline {
            crate::describe::stop_group_and_reap(&mut child);
            break false;
        }
        std::thread::sleep(Duration::from_millis(1));
    };
    let (version, mut sweep) = sweep_for(&donor_version);
    let key = graph.file_name().unwrap().to_str().unwrap();
    let name = CString::new(key).unwrap();
    if copying {
        // Kache can finish copying between observing its staging directory
        // and taking the unit lock. In that case deletion is already safe.
        let _ = sweep.trim(&version, &name, key);
    }
    let output = child.wait_with_output().unwrap();
    assert!(
        copying,
        "seed staging was not observed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    binary(&receiver_slot, "22");

    let events = fs::read_to_string(root.join("r/events.jsonl")).unwrap();
    let attempts: Vec<_> = events
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|event| event["crate_name"] == "probe")
        .map(|event| {
            (
                event["incremental_seed_attempt"].clone(),
                event["incremental_seed"].clone(),
            )
        })
        .collect();
    assert!(
        attempts
            .iter()
            .any(|(_, path)| path == donor_profile.to_str().unwrap()),
        "Kache did not record the donor import: {attempts:?}"
    );
    if graph.join("rustc").exists() {
        let (version, mut sweep) = sweep_for(&donor_version);
        assert!(sweep.trim(&version, &name, key).is_some());
    }
    assert!(!graph.join("rustc").exists());

    source(&donor, 33);
    build(&mut fixture.build(&donor, &donor_slot, None));
    assert!(graph.join("rustc").is_dir());
    binary(&donor_slot, "33");
}
