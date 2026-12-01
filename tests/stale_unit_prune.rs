//! End-to-end CLI wiring test for Cargo 1.100.0 layout v2 stale-unit pruning
//! through the compiled `oxide` binary on a fresh `TMPDIR` fixture.
//!
//! This test asserts wiring only: the warm pass reaches Oxide's release closeout,
//! the pruner visits this run's units and writes its closeout record, and active
//! units stay warm. It does not assert deletion of stale units. Whether a unit is
//! deleted depends on reads during the build window, and the host controls those
//! reads. Deletion outcomes are asserted deterministically by the in-process
//! tests in `src/bin/oxide/cargo_prune.rs` and
//! `src/bin/oxide/store/prune_layout_v2_tests.rs`, through a test-only atime seam.

#![cfg(unix)]

use serde::Deserialize;
use std::collections::BTreeMap;
use std::ffi::{CStr, CString};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const OXIDE: &str = env!("CARGO_BIN_EXE_oxide");
const TOOLCHAIN: &str = "1.100.0";
const TOOLCHAIN_LINE: &str = "cargo 1.100.0 (3acc79c0c ";

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let base = std::env::var_os("OXIDE_TEST_INTERNAL_ROOT")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let template = base.join("stale-unit-prune.XXXXXX");
        let mut name = CString::new(template.as_os_str().as_bytes())
            .unwrap()
            .into_bytes_with_nul();
        // SAFETY: `name` is writable, NUL-terminated and ends in XXXXXX.
        assert!(!unsafe { libc::mkdtemp(name.as_mut_ptr().cast()) }.is_null());
        let name = CStr::from_bytes_until_nul(&name).unwrap();
        Self(fs::canonicalize(PathBuf::from(std::ffi::OsStr::from_bytes(name.to_bytes()))).unwrap())
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn toolchain_installed() -> bool {
    Command::new("rustup")
        .args(["run", TOOLCHAIN, "cargo", "-V"])
        .output()
        .is_ok_and(|output| {
            output.status.success()
                && String::from_utf8_lossy(&output.stdout).starts_with(TOOLCHAIN_LINE)
        })
}

fn set_times(path: &Path, atime: SystemTime, mtime: SystemTime) {
    let c_path = CString::new(path.as_os_str().as_bytes()).unwrap();
    let to_ts = |time: SystemTime| {
        let elapsed = time.duration_since(UNIX_EPOCH).unwrap();
        libc::timespec {
            tv_sec: libc::time_t::try_from(elapsed.as_secs()).unwrap(),
            tv_nsec: libc::c_long::try_from(elapsed.subsec_nanos()).unwrap(),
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

fn run_oxide(scratch: &Path, checkout: &Path, pool: &Path, args: &[&str]) -> Output {
    let home = scratch.join("home");
    fs::create_dir_all(&home).unwrap();
    let mut command = Command::new(OXIDE);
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
        .env("OXIDE_COLD_SEED", "0")
        // Prints each closeout phase, so a pass that reached pruning is visible.
        .env("OXIDE_TRACE_RELEASE", "1")
        .env("RUSTUP_TOOLCHAIN", TOOLCHAIN)
        .env("TMPDIR", scratch)
        .env("TMP", scratch)
        .env("TEMP", scratch)
        .args(args);
    for name in ["RUSTUP_HOME", "CARGO_HOME", "LANG"] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    command.output().expect("run oxide")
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
    let mut units: Vec<PathBuf> = fs::read_dir(build_dir.join("debug/build/probe"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.join("fingerprint").is_dir())
        .collect();
    units.sort();
    units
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
    units: BTreeMap<String, ActivityUnit>,
}

#[derive(Debug, Deserialize)]
struct ActivityUnit {
    observed_mtime_ms: u64,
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
    let scratch = Scratch::new();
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
    let old = SystemTime::now() - Duration::from_secs(30 * 86_400);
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
        // A mount that reports atime must close out and visit this run's units.
        let record = record.unwrap_or_else(|| {
            panic!(
                "this mount reports atime, so the warm pass must close out and write \
                 its record, but none was written:\n{stderr3}"
            )
        });
        assert!(
            record
                .units
                .values()
                .any(|unit| unit.observed_mtime_ms <= old_ms + 1000),
            "the pruner recorded none of this run's units:\n{record:?}\n{stderr3}"
        );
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
