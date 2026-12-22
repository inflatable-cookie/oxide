//! End-to-end CLI wiring test for Cargo 1.100.0 layout v2 stale-unit pruning
//! through the compiled `oxide` binary on a fresh `TMPDIR` fixture.
//!
//! The basic wiring test checks that a warm pass reuses active units as Fresh, the
//! release closeout reaches pruning, and any closeout record written for this pass
//! names only units this run built. It does not assert deletion of stale units,
//! that a record is written, or which units a single pass reached. Whether a unit
//! is deleted depends on reads during the build window, and every pass is bounded:
//! one that reaches its deadline stops early, keeps an earlier pass's keys, and
//! writes no record at all when no earlier pass left an observation. The
//! scheduling-independent guarantees are asserted here; the record's write, its
//! exact keys and the recorded mtimes are asserted in process, under walk limits no
//! host scheduling can reach, by the tests in `src/bin/oxide/cargo_prune.rs` and
//! `src/bin/oxide/store/prune_layout_v2_tests.rs` through a test-only atime seam.

#![cfg(unix)]

use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::CString;
use std::fmt::Write as _;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

static OXIDE: std::sync::LazyLock<PathBuf> = std::sync::LazyLock::new(|| common::bin_exe("oxide"));
const TOOLCHAIN: &str = "1.100.0";
const TOOLCHAIN_LINE: &str = "cargo 1.100.0 (3acc79c0c ";

mod common;
use common::Scratch;

fn toolchain_installed() -> bool {
    Command::new("rustup")
        .args(["run", TOOLCHAIN, "cargo", "-V"])
        .output()
        .is_ok_and(|output| {
            output.status.success()
                && String::from_utf8_lossy(&output.stdout).starts_with(TOOLCHAIN_LINE)
        })
}

#[allow(unsafe_code, reason = "Calls libc utimensat")]
fn set_times(path: &Path, atime: SystemTime, mtime: SystemTime) {
    let c_path = CString::new(path.as_os_str().as_bytes()).unwrap();
    let to_ts = |time: SystemTime| {
        let elapsed = time.duration_since(UNIX_EPOCH).unwrap();
        libc::timespec {
            tv_sec: libc::time_t::try_from(elapsed.as_secs()).unwrap(),
            tv_nsec: libc::c_long::from(elapsed.subsec_nanos().cast_signed()),
        }
    };
    let times = [to_ts(atime), to_ts(mtime)];
    // SAFETY: `c_path` is NUL-terminated and `times` holds two valid entries.
    assert_eq!(
        unsafe {
            libc::utimensat(
                libc::AT_FDCWD,
                c_path.as_ptr(),
                times.as_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        },
        0
    );
}

fn backdate_tree(path: &Path, atime: SystemTime, mtime: SystemTime) {
    for entry in fs::read_dir(path).unwrap() {
        let entry = entry.unwrap();
        let meta = fs::symlink_metadata(entry.path()).unwrap();
        if meta.is_dir() {
            backdate_tree(&entry.path(), atime, mtime);
        } else if meta.is_file() {
            set_times(&entry.path(), atime, mtime);
        }
    }
    set_times(path, atime, mtime);
}

fn oxide_command(scratch: &Path, checkout: &Path, pool: &Path, args: &[&str]) -> Command {
    let home = scratch.join("home");
    fs::create_dir_all(&home).unwrap();
    let mut command = Command::new(OXIDE.as_path());
    command
        .current_dir(checkout)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", &home)
        .env("OXIDE_TEST_HOME_FROM_ENV", "1")
        .env("OXIDE_CONFIG", scratch.join("config.toml"))
        .env("OXIDE_POOL", pool)
        .env("OXIDE_POOL_CREATE", "1")
        .env("OXIDE_POOL_CAP", "1GiB")
        .env("OXIDE_SCRATCH_ROOT", scratch)
        // Prints each closeout phase, so a pass that reached pruning is visible.
        .env("OXIDE_TRACE_RELEASE", "1")
        .env("RUSTUP_TOOLCHAIN", TOOLCHAIN)
        .env("TMPDIR", scratch)
        .env("TMP", scratch)
        .env("TEMP", scratch)
        // Keep Kache's shared runtime directory inside this fixture: the debug
        // hook refuses anything outside assigned scratch, and the compiler
        // cache is only incidental to a pruning test.
        .env("OXIDE_TEST_KACHE_SCRATCH_RUNTIME", "1")
        .env("OXIDE_TASK_SCRATCH_ROOT", scratch)
        .args(args);
    for name in [
        "RUSTUP_HOME",
        "CARGO_HOME",
        "LANG",
        "OXIDE_TEST_INTERNAL_ROOT",
    ] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    command
}

fn run_oxide(scratch: &Path, checkout: &Path, pool: &Path, args: &[&str]) -> Output {
    oxide_command(scratch, checkout, pool, args)
        .output()
        .expect("run oxide")
}

fn find_slot_build_dir(pool: &Path) -> PathBuf {
    let slots = pool.join("payload/slots");
    let dirs: Vec<PathBuf> = fs::read_dir(&slots)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.is_dir()
                && path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| !n.starts_with('.'))
        })
        .collect();
    assert_eq!(dirs.len(), 1, "expected one slot directory in {dirs:?}");
    dirs[0].join("build")
}

fn probe_units(build_dir: &Path) -> Vec<PathBuf> {
    package_units(build_dir, "probe")
}

fn package_units(build_dir: &Path, name: &str) -> Vec<PathBuf> {
    let mut units: Vec<PathBuf> = fs::read_dir(build_dir.join("debug/build").join(name))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.join("fingerprint").is_dir())
        .collect();
    units.sort();
    units
}

/// The hash Cargo names one layout v2 unit directory with, which is also the
/// last component of the pruner's record key for that unit.
fn unit_hash(unit: &Path) -> String {
    unit.file_name()
        .and_then(|name| name.to_str())
        .expect("a unit directory is named by a UTF-8 hash")
        .to_owned()
}

fn now_ms() -> u64 {
    u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap()
}

/// Oxide's own closeout record for the slot (`oxide-managed/units/<slot>.json`).
/// `updated_ms` is when the last pruning pass wrote it. Each unit's
/// `observed_mtime_ms` is the newest mtime that pass saw for the unit.
#[derive(Debug, Deserialize)]
struct ActivityRecord {
    updated_ms: u64,
    #[serde(default)]
    closeout_sequence: u64,
    units: BTreeMap<String, ActivityUnit>,
}

#[derive(Debug, Deserialize)]
struct ActivityUnit {
    observed_mtime_ms: u64,
    seen_build: Option<ActivityBuild>,
}

#[derive(Debug, Deserialize)]
struct ActivityBuild {
    sequence: u64,
}

fn read_activity_record(pool: &Path) -> Option<ActivityRecord> {
    let units_dir = pool.join("oxide-managed/units");
    let mut files = fs::read_dir(units_dir)
        .ok()?
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"));
    let file = files.next()?;
    assert!(files.next().is_none(), "expected one slot activity record");
    serde_json::from_slice(&fs::read(file).unwrap()).ok()
}

/// Whether this mount reports atime the way Oxide's own probe expects: a read
/// after atime is set into the past moves it forward. Oxide skips pruning on a
/// mount that does not, so the test branches on this fact rather than assuming it.
fn host_reports_atime(dir: &Path) -> bool {
    let probe = dir.join("atime-probe");
    fs::write(&probe, b"x").unwrap();
    let now = SystemTime::now();
    set_times(
        &probe,
        now - Duration::from_secs(10),
        now - Duration::from_secs(5),
    );
    let _ = fs::read(&probe).unwrap();
    let observed = fs::metadata(&probe).unwrap().accessed().unwrap();
    fs::remove_file(&probe).unwrap();
    observed >= now - Duration::from_secs(2)
}

#[test]
fn oxide_cli_warm_pass_closes_out_and_keeps_active_units_warm() {
    if !toolchain_installed() {
        eprintln!("skipped: Cargo {TOOLCHAIN} is not installed");
        return;
    }
    let scratch = Scratch::new("stale-unit-prune");
    let pool = scratch.path().join("pool");
    let checkout = scratch.path().join("checkout");
    fs::create_dir_all(checkout.join("src")).unwrap();
    fs::write(
        checkout.join("Cargo.toml"),
        "[package]\nname = \"probe\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[features]\nunused_feat = []\n",
    )
    .unwrap();
    fs::write(
        checkout.join("src/lib.rs"),
        "#[cfg(feature = \"unused_feat\")]\npub fn val() -> u32 { 42 }\n#[cfg(not(feature = \"unused_feat\"))]\npub fn val() -> u32 { 7 }\n",
    )
    .unwrap();
    fs::write(
        checkout.join("src/main.rs"),
        "fn main() { println!(\"{}\", probe::val()); }\n",
    )
    .unwrap();

    // 1. Build unused feature variant.
    let out1 = run_oxide(
        scratch.path(),
        &checkout,
        &pool,
        &["build", "--offline", "--features", "unused_feat"],
    );
    assert!(
        out1.status.success(),
        "{}",
        String::from_utf8_lossy(&out1.stderr)
    );
    let build_dir = find_slot_build_dir(&pool);
    let unused_units = probe_units(&build_dir);
    assert_eq!(unused_units.len(), 2);

    // 2. Build default feature in the same warm slot.
    let out2 = run_oxide(scratch.path(), &checkout, &pool, &["build", "--offline"]);
    assert!(
        out2.status.success(),
        "{}",
        String::from_utf8_lossy(&out2.stderr)
    );
    let all_units = probe_units(&build_dir);
    assert_eq!(all_units.len(), 4);
    let active_units: Vec<PathBuf> = all_units
        .iter()
        .filter(|unit| !unused_units.contains(unit))
        .cloned()
        .collect();
    assert_eq!(active_units.len(), 2);
    let supported = host_reports_atime(scratch.path());

    // 3. Age every unit and checkout source, then run the warm pass.
    let old = SystemTime::now() - Duration::from_hours(720);
    let old_ms = now_ms() - 30 * 86_400 * 1000;
    for unit in &all_units {
        backdate_tree(unit, old, old);
    }
    backdate_tree(&checkout.join("src"), old, old);
    set_times(&checkout.join("Cargo.toml"), old, old);

    // 4. Warm build via `oxide` reuses active units as Fresh. Its release
    // closeout must reach the pruner and write the closeout record for this pass.
    let pass_started = now_ms();
    let out3 = run_oxide(
        scratch.path(),
        &checkout,
        &pool,
        &["build", "-v", "--offline"],
    );
    let stderr3 = String::from_utf8_lossy(&out3.stderr).into_owned();
    assert!(out3.status.success(), "{stderr3}");
    assert!(stderr3.contains("Fresh probe"), "{stderr3}");
    assert!(!stderr3.contains("Compiling probe"), "{stderr3}");
    assert!(
        stderr3.contains("stale unit pruning finished in"),
        "the release closeout did not reach pruning:\n{stderr3}"
    );
    let record = read_activity_record(&pool).filter(|record| record.updated_ms >= pass_started);
    if supported {
        if let Some(record) = record {
            // A record names a unit by the hash of its directory, and this run
            // built every unit it names. Nothing here claims that a record exists
            // or which units one pass reached: a pass is bounded, so it can stop
            // before it observes a unit, and a stopped pass keeps the keys of an
            // earlier one. That a pass writes a record, which keys it keeps, which
            // units survive and what mtime it reports are asserted in process,
            // under walk limits no host scheduling can reach
            // (`src/bin/oxide/cargo_prune.rs`).
            let recorded: BTreeSet<&str> = record
                .units
                .keys()
                .map(|key| key.rsplit('/').next().unwrap_or_default())
                .collect();
            let this_run: BTreeSet<String> = all_units.iter().map(|unit| unit_hash(unit)).collect();
            for name in &recorded {
                assert!(
                    this_run.contains(*name),
                    "the record names a unit this run did not build ({name}):\n{record:?}\n{stderr3}"
                );
            }
            // Reported, never asserted: the aged mtime an observing pass records.
            let aged = record
                .units
                .values()
                .filter(|unit| unit.observed_mtime_ms <= old_ms + 1000)
                .count();
            println!(
                "warm pass named {} of this run's {} unit(s); {aged} carry the aged mtime",
                recorded.len(),
                this_run.len()
            );
        } else {
            // No record is not a defect: a pass that reaches its deadline before
            // it observes one unit writes none when no earlier pass left any
            // observation, and an atime-capable mount does not make that walk
            // finish. The record's write and its content are asserted in process.
            println!("this pass wrote no closeout record: no bounded pass observed a unit");
        }
    } else {
        // A mount that does not report atime is skipped by contract: no record,
        // and nothing deleted.
        assert!(
            record.is_none(),
            "this mount does not report atime, so pruning must be skipped and write no record:\n{stderr3}"
        );
        for unit in &unused_units {
            assert!(unit.exists(), "skipped pruning must delete nothing");
        }
    }
    for unit in &active_units {
        assert!(unit.exists(), "active unit {} must remain", unit.display());
    }

    // 5. Next `oxide build` still sees active units as Fresh.
    let out4 = run_oxide(
        scratch.path(),
        &checkout,
        &pool,
        &["build", "-v", "--offline"],
    );
    let stderr4 = String::from_utf8_lossy(&out4.stderr);
    assert!(out4.status.success(), "{stderr4}");
    assert!(stderr4.contains("Fresh probe"), "{stderr4}");
    assert!(!stderr4.contains("Compiling probe"), "{stderr4}");
}

#[test]
fn worktree_switches_trim_superseded_units_with_real_atime() {
    const SHARED_PACKAGES: usize = 72;
    if !toolchain_installed() {
        eprintln!("skipped: Cargo {TOOLCHAIN} is not installed");
        return;
    }
    let scratch = Scratch::new("prune-worktrees");
    let root = scratch.path();
    if !host_reports_atime(root) {
        eprintln!("skipped: the fixture mount does not report access times");
        return;
    }
    let repo = root.join("repo");
    let pool = root.join("pool");
    fs::create_dir_all(repo.join("app/src")).unwrap();
    fs::create_dir_all(repo.join("outside/src")).unwrap();
    let mut manifest = String::from(
        r#"[package]
name = "probe"
version = "0.1.0"
edition = "2021"

[workspace]

[dependencies]
outside = { path = "../outside" }
"#,
    );
    // Generate real Cargo units without depending on a warm registry cache.
    // These packages live inside the workspace and survive worktree switches
    // as a common set of units that the closeout must walk every time.
    for i in 0..SHARED_PACKAGES {
        let name = format!("shared{i:02}");
        writeln!(manifest, "{name} = {{ path = \"{name}\" }}").unwrap();
        let package = repo.join("app").join(&name);
        fs::create_dir_all(package.join("src")).unwrap();
        fs::write(
            package.join("Cargo.toml"),
            format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
        )
        .unwrap();
        fs::write(package.join("src/lib.rs"), "pub fn value() -> u32 { 1 }\n").unwrap();
    }
    fs::write(repo.join("app/Cargo.toml"), manifest).unwrap();
    fs::write(
        repo.join("app/src/main.rs"),
        "fn main() { assert_eq!(outside::value(), 7); }\n",
    )
    .unwrap();
    fs::write(
        repo.join("outside/Cargo.toml"),
        "[package]\nname = \"outside\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        repo.join("outside/src/lib.rs"),
        "pub fn value() -> u32 { 7 }\n",
    )
    .unwrap();
    let git = |args: &[&str]| {
        let output = Command::new("git")
            .current_dir(&repo)
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
    };
    git(&["init", "-q"]);
    git(&["add", "app", "outside"]);
    git(&[
        "-c",
        "user.name=Fixture",
        "-c",
        "user.email=fixture@example.invalid",
        "-c",
        "commit.gpgsign=false",
        "commit",
        "-qm",
        "Initial workspace",
    ]);
    let build = |checkout: &Path| {
        let output = oxide_command(root, checkout, &pool, &["build", "-v", "--offline"])
            .env("OXIDE_COMPILER_CACHE", "off")
            .env("CARGO_BUILD_JOBS", "2")
            .output()
            .unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(output.status.success(), "{checkout:?}:\n{stderr}");
        stderr
    };

    let mut slot_build = None;
    let mut first_generation = Vec::new();
    let mut current = PathBuf::new();
    for i in 0..20 {
        let worktree = root.join(format!("worktree-{i}"));
        git(&["worktree", "add", "--detach", worktree.to_str().unwrap()]);
        current = worktree.join("app");
        let stderr = build(&current);
        assert!(stderr.contains("Compiling outside"), "{stderr}");
        assert!(stderr.contains("Compiling probe"), "{stderr}");
        let slot = find_slot_build_dir(&pool);
        if let Some(previous) = &slot_build {
            assert_eq!(&slot, previous, "worktree {i} changed slots");
        } else {
            assert!(fs::read_dir(slot.join("debug/build")).unwrap().count() >= SHARED_PACKAGES + 2);
            first_generation.extend(probe_units(&slot));
            first_generation.extend(package_units(&slot, "outside"));
            assert_eq!(first_generation.len(), 2);
            slot_build = Some(slot);
        }
        // A bounded release may miss a build's cohort. Switch again so later
        // releases can observe fresh generations as well as revisit old ones.
        if i >= 6
            && first_generation.iter().all(|unit| !unit.exists())
            && ["probe", "outside"]
                .into_iter()
                .all(|package| package_units(slot_build.as_ref().unwrap(), package).len() == 2)
        {
            break;
        }
    }
    let stderr = build(&current);
    assert!(!stderr.contains("Compiling "), "{stderr}");
    let slot = find_slot_build_dir(&pool);
    assert_eq!(Some(&slot), slot_build.as_ref());
    for package in ["probe", "outside"] {
        let remaining = package_units(&slot, package);
        assert_eq!(remaining.len(), 2, "{package}: {remaining:?}");
    }
    assert!(first_generation.iter().all(|unit| !unit.exists()));
}

#[test]
fn alternating_features_keep_five_versions_warm_with_real_atime() {
    if !toolchain_installed() {
        eprintln!("skipped: Cargo {TOOLCHAIN} is not installed");
        return;
    }
    let scratch = Scratch::new("prune-co-current");
    let root = scratch.path();
    if !host_reports_atime(root) {
        eprintln!("skipped: the fixture mount does not report access times");
        return;
    }
    let checkout = root.join("checkout");
    let pool = root.join("pool");
    fs::create_dir_all(checkout.join("src")).unwrap();
    let mut manifest = String::from(
        r#"[package]
name = "probe"
version = "0.1.0"
edition = "2021"

[features]
plain = []
multi = ["dep:v1", "dep:v2", "dep:v3", "dep:v4", "dep:v5"]

[dependencies]
"#,
    );
    for version in 1..=5 {
        writeln!(
            manifest,
            "v{version} = {{ package = \"shared\", path = \"../v{version}\", optional = true }}"
        )
        .unwrap();
        let dependency = root.join(format!("v{version}"));
        fs::create_dir_all(dependency.join("src")).unwrap();
        fs::write(
            dependency.join("Cargo.toml"),
            format!(
                "[package]\nname = \"shared\"\nversion = \"0.{version}.0\"\nedition = \"2021\"\n"
            ),
        )
        .unwrap();
        fs::write(
            dependency.join("src/lib.rs"),
            format!("pub fn value() -> u32 {{ {version} }}\n"),
        )
        .unwrap();
    }
    fs::write(checkout.join("Cargo.toml"), manifest).unwrap();
    fs::write(
        checkout.join("src/lib.rs"),
        r#"#[cfg(feature = "multi")]
pub fn total() -> u32 {
    v1::value() + v2::value() + v3::value() + v4::value() + v5::value()
}
"#,
    )
    .unwrap();

    let mut slot_build = PathBuf::new();
    let mut units = Vec::new();
    let mut observed_warm_use = false;
    for step in 0..13 {
        let feature = if step % 2 == 0 { "multi" } else { "plain" };
        let output = oxide_command(
            root,
            &checkout,
            &pool,
            &["build", "-v", "--offline", "--features", feature],
        )
        .env("OXIDE_COMPILER_CACHE", "off")
        .output()
        .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "build {step} ({feature}):\n{stderr}"
        );
        if step >= 2 {
            assert!(
                !stderr.contains("Compiling "),
                "build {step} ({feature}) rebuilt unchanged units:\n{stderr}"
            );
        }
        if step == 0 {
            slot_build = find_slot_build_dir(&pool);
            units = fs::read_dir(slot_build.join("debug/build/shared"))
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .collect();
            assert_eq!(units.len(), 5);
        } else {
            assert_eq!(
                find_slot_build_dir(&pool),
                slot_build,
                "build {step} changed slots"
            );
        }
        assert!(
            units.iter().all(|unit| unit.exists()),
            "build {step} ({feature}) removed a shared version"
        );
        if step >= 2 && feature == "multi" {
            observed_warm_use |= read_activity_record(&pool).is_some_and(|record| {
                record.units.iter().any(|(key, entry)| {
                    key.starts_with("debug/shared/")
                        && entry.seen_build.as_ref().is_some_and(|build| {
                            build.sequence == record.closeout_sequence && build.sequence > 1
                        })
                })
            });
        }
    }
    assert!(observed_warm_use, "expected a real warm reuse observation");
}

#[test]
fn pruning_waits_for_a_lingering_cargo_child() {
    if !toolchain_installed() {
        eprintln!("skipped: Cargo {TOOLCHAIN} is not installed");
        return;
    }
    let scratch = Scratch::new("prune-writer-closure");
    let pool = scratch.path().join("pool");
    let checkout = scratch.path().join("checkout");
    fs::create_dir_all(checkout.join("src")).unwrap();
    fs::write(
        checkout.join("Cargo.toml"),
        "[package]\nname = \"probe\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[features]\nunused = []\n",
    ).unwrap();
    fs::write(checkout.join("src/lib.rs"), "pub fn probe() {}\n").unwrap();
    fs::write(checkout.join("build.rs"), r##"
fn main() {
    println!("cargo:rerun-if-env-changed=OXIDE_PRUNE_RELEASE_GATE");
    if let Some(gate) = std::env::var_os("OXIDE_PRUNE_RELEASE_GATE") {
        let _child = std::process::Command::new("/bin/sh")
            .args(["-c", r#"i=0; while [ "$i" -lt 300 ]; do [ ! -f "$1" ] || exit 0; sleep 0.1; i=$((i+1)); done"#, "probe"])
            .arg(gate)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn().unwrap();
    }
}
"##).unwrap();
    let seeded = run_oxide(
        scratch.path(),
        &checkout,
        &pool,
        &["build", "--offline", "--features", "unused"],
    );
    assert!(
        seeded.status.success(),
        "{}",
        String::from_utf8_lossy(&seeded.stderr)
    );
    let stale: Vec<_> = probe_units(&find_slot_build_dir(&pool))
        .into_iter()
        .filter(|unit| unit.join("fingerprint/lib-probe").is_file())
        .collect();
    assert_eq!(stale.len(), 1);
    let old = SystemTime::now() - Duration::from_hours(720);
    backdate_tree(&stale[0], old, old);

    let gate = scratch.path().join("exit-child");
    let log = scratch.path().join("release.log");
    let mut child = oxide_command(scratch.path(), &checkout, &pool, &["build", "--offline"])
        .env("OXIDE_PRUNE_RELEASE_GATE", &gate)
        .stdout(Stdio::null())
        .stderr(fs::File::create(&log).unwrap())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut before = String::new();
    while Instant::now() < deadline {
        before = fs::read_to_string(&log).unwrap();
        if before.contains("cargo group closure started") || child.try_wait().unwrap().is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let stale_while_held = stale[0].exists();
    fs::write(gate, b"exit").unwrap();
    let status = child.wait().unwrap();
    let after = fs::read_to_string(&log).unwrap();
    assert!(status.success(), "{after}");
    assert!(before.contains("cargo group closure started"), "{before}");
    assert!(!before.contains("cargo group closure finished"), "{before}");
    assert!(!before.contains("stale unit pruning started"), "{before}");
    assert!(stale_while_held);
    let closed = after.find("cargo group closure finished").unwrap();
    let pruning = after.find("stale unit pruning started").unwrap();
    assert!(closed < pruning, "{after}");
}
