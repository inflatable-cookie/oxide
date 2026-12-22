//! Regression tests for Cargo 1.100.0 layout v2 stale-unit pruning on fresh
//! `TMPDIR` fixtures.
//!
//! Verifies with real Cargo 1.100.0 builds that old unused unit directories in
//! a warm layout-v2 slot are pruned under the slot's exclusive Barge hold while
//! active/current units remain warm (`Fresh`) and usable on the next build, and
//! that layout v1 slots (via Cargo 1.100.0's opt-out) are untouched.

use super::tests::{lease, private_lease_fixture};

use crate::cargo_layout::support::{cargo_1_100, toolchain_installed, TOOLCHAIN};
use crate::cargo_prune::{finish_with, prepare_with, seam, Limits};
use crate::identity::SlotKey;
use std::collections::BTreeSet;
use std::ffi::CString;
use std::fmt::Write as _;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const MANIFEST: &str = "\
[package]
name = \"probe\"
version = \"0.1.0\"
edition = \"2021\"

[features]
unused_variant = []
";

fn write_project(dir: &Path) {
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(dir.join("Cargo.toml"), MANIFEST).unwrap();
    fs::write(
        dir.join("src/lib.rs"),
        "\
#[cfg(feature = \"unused_variant\")]
pub fn f() -> u32 { 99 }
#[cfg(not(feature = \"unused_variant\"))]
pub fn f() -> u32 { 7 }
",
    )
    .unwrap();
    fs::write(
        dir.join("src/main.rs"),
        "fn main() { println!(\"{}\", probe::f()); }\n",
    )
    .unwrap();
}

fn cargo_build(checkout: &Path, build: &Path, features: &[&str], opt_out_v1: bool) -> Output {
    let mut cmd = cargo_1_100(checkout);
    cmd.args(["build", "-v", "--offline"])
        .args(features)
        .env("CARGO_BUILD_BUILD_DIR", build)
        .env("CARGO_TERM_COLOR", "never")
        .env("CARGO_TARGET_DIR", checkout.join("target"));
    if opt_out_v1 {
        cmd.env("__CARGO_TEMPORARY_BUILD_DIR_NEW_LAYOUT_OPT_OUT", "1");
    } else {
        cmd.env_remove("__CARGO_TEMPORARY_BUILD_DIR_NEW_LAYOUT_OPT_OUT");
    }
    cmd.output().expect("cargo 1.100.0")
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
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

fn list_unit_entries(root: &Path, dir: &Path, listing: &mut String) {
    let mut paths: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    paths.sort();
    for path in paths {
        let meta = fs::symlink_metadata(&path).unwrap();
        let mtime = meta.modified().unwrap();
        let atime = meta.accessed().unwrap();
        let observed_atime = seam::read_at(meta.dev(), meta.ino(), mtime).unwrap_or(atime);
        writeln!(
            listing,
            "  {} mode={:#o} mtime={mtime:?} atime={atime:?} observed_atime={observed_atime:?}",
            path.strip_prefix(root).unwrap().display(),
            meta.mode(),
        )
        .unwrap();
        if meta.is_dir() {
            list_unit_entries(root, &path, listing);
        }
    }
}

fn probe_unit_dirs(build_dir: &Path) -> Vec<PathBuf> {
    let mut units: Vec<PathBuf> = fs::read_dir(build_dir.join("debug/build/probe"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.join("fingerprint").is_dir())
        .collect();
    units.sort();
    units
}

fn limits() -> Limits {
    Limits {
        max_age: Duration::from_hours(168),
        max_elapsed: Duration::from_secs(5),
        max_profiles: 16,
        max_packages: 4_096,
        max_units: 16_384,
        max_entries: 50_000,
        max_depth: 32,
        max_deletions: 256,
    }
}

#[test]
fn old_unused_v2_units_are_pruned_while_active_units_remain_warm_and_usable() {
    if !toolchain_installed() {
        eprintln!("skipped: Cargo {TOOLCHAIN} is not installed");
        return;
    }
    let _seam = seam::scope();
    let (root, store, key) = private_lease_fixture();
    write_project(&key.checkout);

    // Build 1: build the `unused_variant` feature into the fresh layout-v2 slot.
    let first = lease(&store, &key, None).expect("first lease");
    let out1 = cargo_build(
        &key.checkout,
        &first.build_dir,
        &["--features", "unused_variant"],
        false,
    );
    assert!(out1.status.success(), "{}", text(&out1.stderr));
    let unused_units = probe_unit_dirs(&first.build_dir);
    assert_eq!(
        unused_units.len(),
        2,
        "lib and bin units for unused_variant"
    );
    let _ = finish_with(&first, store.control(), None, limits());
    store.release(first, None).unwrap();

    // Build 2: build the default feature in the same warm slot, creating the
    // active lib and bin unit directories alongside the unused ones.
    let second = lease(&store, &key, None).expect("second lease");
    assert!(second.reused);
    let session2 = prepare_with(&second.build_dir, limits());
    let out2 = cargo_build(&key.checkout, &second.build_dir, &[], false);
    assert!(out2.status.success(), "{}", text(&out2.stderr));
    let all_units = probe_unit_dirs(&second.build_dir);
    assert_eq!(all_units.len(), 4, "2 unused + 2 active unit directories");
    let active_units: Vec<PathBuf> = all_units
        .iter()
        .filter(|u| !unused_units.contains(u))
        .cloned()
        .collect();
    assert_eq!(active_units.len(), 2);
    let report2 = finish_with(&second, store.control(), session2, limits());
    assert_eq!(report2.pruned_units, 0, "all units are recent");
    store.release(second, None).unwrap();

    // Build 3: warm reuse of active units. Unused units are untouched by Cargo
    // and pruned before slot release while holding the exclusive Barge hold.
    // Cargo's reads of the active units are recorded through the seam, so the
    // outcome does not depend on the host's atime policy or on readers.
    let third = lease(&store, &key, None).expect("third lease");
    assert!(third.reused);
    assert!(third.has_exclusive_hold());
    let old = SystemTime::now() - Duration::from_hours(720);
    for unit in &all_units {
        backdate_tree(unit, old, old);
    }
    backdate_tree(&key.checkout.join("src"), old, old);
    set_times(&key.checkout.join("Cargo.toml"), old, old);
    let session3 = prepare_with(&third.build_dir, limits()).expect("pre-build session");
    for unit in &active_units {
        for entry in fs::read_dir(unit.join("fingerprint")).unwrap() {
            seam::simulate_read(&entry.unwrap().path(), SystemTime::now());
        }
    }
    let out3 = cargo_build(&key.checkout, &third.build_dir, &[], false);
    let stderr3 = text(&out3.stderr);
    assert!(out3.status.success(), "{stderr3}");
    assert!(stderr3.contains("Fresh probe"), "{stderr3}");
    assert!(!stderr3.contains("Compiling probe"), "{stderr3}");
    let report3 = finish_with(&third, store.control(), Some(session3), limits());
    assert_eq!(report3.pruned_units, 2, "both untouched, aged unused units");
    for unit in &unused_units {
        assert!(
            !unit.exists(),
            "stale unit {} must be pruned",
            unit.display()
        );
    }
    for unit in &active_units {
        assert!(
            unit.exists(),
            "active unit {} must stay warm",
            unit.display()
        );
    }
    store.release(third, None).unwrap();

    // Build 4: next build still sees active units as Fresh and produces working binary.
    let fourth = lease(&store, &key, None).expect("fourth lease");
    let out4 = cargo_build(&key.checkout, &fourth.build_dir, &[], false);
    let stderr4 = text(&out4.stderr);
    assert!(out4.status.success(), "{stderr4}");
    assert!(stderr4.contains("Fresh probe"), "{stderr4}");
    assert!(!stderr4.contains("Compiling probe"), "{stderr4}");
    let bin = std::process::Command::new(key.checkout.join("target/debug/probe"))
        .output()
        .expect("probe binary");
    assert_eq!(text(&bin.stdout).trim(), "7");
    store.release(fourth, None).unwrap();

    fs::remove_dir_all(root).unwrap();
}

fn git(dir: &Path, args: &[&str]) {
    let output = std::process::Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "{args:?}: {}",
        text(&output.stderr)
    );
}

fn cargo_test_build(checkout: &Path, build_dir: &Path) -> Output {
    let mut command = cargo_1_100(checkout);
    // Inherit incremental mode as the build does so both commands use the
    // same profile for shared dependencies and executables.
    command
        .args([
            "test",
            "-v",
            "--offline",
            "--test",
            "generation",
            "--no-run",
        ])
        .env("CARGO_BUILD_BUILD_DIR", build_dir)
        .env("CARGO_TARGET_DIR", checkout.join("target"))
        .env_remove("__CARGO_TEMPORARY_BUILD_DIR_NEW_LAYOUT_OPT_OUT");
    if cfg!(target_os = "macos") {
        command.env("CARGO_PROFILE_DEV_SPLIT_DEBUGINFO", "packed");
    }
    let output = command.output().expect("cargo 1.100.0 test");
    assert!(output.status.success(), "{}", text(&output.stderr));
    output
}

fn build_with_debug_info(checkout: &Path, build_dir: &Path, features: &[&str]) -> Output {
    let mut command = cargo_1_100(checkout);
    command
        .args(["build", "-v", "--offline"])
        .args(features)
        .env("CARGO_BUILD_BUILD_DIR", build_dir)
        .env("CARGO_TARGET_DIR", checkout.join("target"))
        .env_remove("__CARGO_TEMPORARY_BUILD_DIR_NEW_LAYOUT_OPT_OUT");
    if cfg!(target_os = "macos") {
        command.env("CARGO_PROFILE_DEV_SPLIT_DEBUGINFO", "packed");
    }
    let output = command.output().expect("cargo 1.100.0 build");
    assert!(output.status.success(), "{}", text(&output.stderr));
    output
}

fn checkout_fixture(repo: &Path) {
    let app = repo.join("app");
    write_project(&app);
    fs::write(
        app.join("Cargo.toml"),
        format!(
            "{MANIFEST}\n[workspace]\n\n[dependencies]\noutside = {{ path = \"../outside\" }}\n"
        ),
    )
    .unwrap();
    fs::write(
        app.join("src/main.rs"),
        "fn main() { println!(\"{}\", outside::value()); }\n",
    )
    .unwrap();
    fs::create_dir_all(app.join("tests")).unwrap();
    fs::write(
        app.join("tests/generation.rs"),
        "#[test] fn works() { assert_eq!(outside::value(), 7); }\n",
    )
    .unwrap();
    let outside = repo.join("outside");
    fs::create_dir_all(outside.join("src")).unwrap();
    fs::write(
        outside.join("Cargo.toml"),
        "[package]\nname = \"outside\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(outside.join("src/lib.rs"), "pub fn value() -> u32 { 7 }\n").unwrap();
    fs::write(
        outside.join("build.rs"),
        "fn main() { println!(\"cargo:rerun-if-changed=build.rs\"); }\n",
    )
    .unwrap();
    git(repo, &["init", "-q"]);
    git(repo, &["add", "app", "outside"]);
    git(
        repo,
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "Initial workspace",
        ],
    );
}

#[test]
fn real_cargo_releases_trim_worktree_generations_and_keep_feature_selections_warm() {
    if !toolchain_installed() {
        eprintln!("skipped: Cargo {TOOLCHAIN} is not installed");
        return;
    }
    let _seam = seam::scope();
    let (root, store, key) = private_lease_fixture();
    let repo = root.join("repo");
    checkout_fixture(&repo);
    let first = lease(&store, &key, None).expect("first lease");
    store.release(first, None).unwrap();
    let held = lease(&store, &key, None).expect("warm lease");
    assert!(held.reused);
    let old = SystemTime::now() - Duration::from_secs(3600);
    let mut generations = Vec::new();
    let mut seen_units = BTreeSet::new();
    let mut current = PathBuf::new();
    for i in 0..4 {
        let worktree = root.join(format!("w{i}"));
        git(
            &repo,
            &["worktree", "add", "--detach", worktree.to_str().unwrap()],
        );
        current = worktree.join("app");
        build_with_debug_info(&current, &held.build_dir, &[]);
        cargo_test_build(&current, &held.build_dir);
        let mut units = probe_unit_dirs(&held.build_dir);
        units.extend(
            fs::read_dir(held.build_dir.join("debug/build/outside"))
                .unwrap()
                .map(|entry| entry.unwrap().path()),
        );
        units.retain(|unit| seen_units.insert(unit.clone()));
        let find_output = |predicate: fn(&str) -> bool| {
            let mut matches = units
                .iter()
                .flat_map(|unit| fs::read_dir(unit.join("out")).unwrap())
                .map(Result::unwrap)
                .filter(|entry| {
                    entry.file_type().unwrap().is_file()
                        && predicate(entry.file_name().to_str().unwrap())
                });
            let output = matches.next().expect("new Cargo artifact").path();
            assert!(
                matches.next().is_none(),
                "multiple new Cargo units for {output:?} in worktree {i}"
            );
            output
        };
        let binary = find_output(|name| name == "probe");
        let test = find_output(|name| {
            name.strip_prefix("generation-")
                .is_some_and(|hash| hash.len() == 16)
        });
        let library = find_output(|name| {
            name.starts_with("liboutside-")
                && Path::new(name).extension().is_some_and(|ext| ext == "rlib")
        });
        let build_script = find_output(|name| name == "build_script_build");
        if cfg!(target_os = "macos") {
            for exe in [&binary, &test] {
                assert!(exe.with_extension("dSYM").is_dir(), "{exe:?}");
            }
        }
        let generation = [binary, test, library, build_script].map(|artifact| {
            let unit = artifact.parent().unwrap().parent().unwrap().to_path_buf();
            if i < 3 {
                let time = old + Duration::from_secs(i * 60);
                backdate_tree(&unit, time, time);
            }
            unit
        });
        generations.push(generation);
    }

    let session = prepare_with(&held.build_dir, limits()).expect("pre-build session");
    for output in [
        build_with_debug_info(&current, &held.build_dir, &[]),
        cargo_test_build(&current, &held.build_dir),
    ] {
        assert!(
            !text(&output.stderr).contains("Compiling "),
            "{}",
            text(&output.stderr)
        );
    }
    for path in &generations[3] {
        // Keep the current generation observable even when the fixture mount
        // uses the deterministic atime seam.
        let primary = fs::read_dir(path.join("fingerprint"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| {
                path.extension().is_none()
                    && !path
                        .file_name()
                        .unwrap()
                        .to_string_lossy()
                        .starts_with("dep-")
                    && !path
                        .file_name()
                        .unwrap()
                        .to_string_lossy()
                        .starts_with("output-")
            })
            .unwrap();
        seam::simulate_read(&primary, SystemTime::now());
    }
    let report = finish_with(&held, store.control(), Some(session), limits());
    let survivors: Vec<_> = generations[..2]
        .iter()
        .flatten()
        .filter(|unit| unit.exists())
        .collect();
    if !survivors.is_empty() {
        let mut listing = String::new();
        for unit in survivors {
            writeln!(
                listing,
                "{}",
                unit.strip_prefix(&held.build_dir).unwrap().display()
            )
            .unwrap();
            list_unit_entries(unit, unit, &mut listing);
        }
        let record = store
            .control()
            .join("units")
            .join(format!("{}.json", held.slot_id));
        let record = fs::read_to_string(record).unwrap_or_else(|error| error.to_string());
        panic!("superseded units survived {report:?}:\n{listing}\nActivity: {record}");
    }
    assert!(report.pruned_units >= 8, "{report:?}");
    assert!(generations[2..].iter().flatten().all(|unit| unit.exists()));
    store.release(held, None).unwrap();

    for (i, features) in [
        &[][..],
        &["--features", "unused_variant"][..],
        &[],
        &["--features", "unused_variant"],
        &[],
        &["--features", "unused_variant"],
    ]
    .into_iter()
    .enumerate()
    {
        let held = lease(&store, &key, None).expect("warm lease");
        let session = prepare_with(&held.build_dir, limits()).expect("pre-build session");
        let output = build_with_debug_info(&current, &held.build_dir, features);
        if i == 0 {
            let harness = cargo_test_build(&current, &held.build_dir);
            assert!(
                !text(&harness.stderr).contains("Compiling "),
                "{}",
                text(&harness.stderr)
            );
        }
        if i != 1 {
            assert!(
                !text(&output.stderr).contains("Compiling "),
                "{}",
                text(&output.stderr)
            );
        }
        let _ = finish_with(&held, store.control(), Some(session), limits());
        store.release(held, None).unwrap();
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn alternating_features_keep_three_co_current_versions_warm() {
    if !toolchain_installed() {
        eprintln!("skipped: Cargo {TOOLCHAIN} is not installed");
        return;
    }
    let _seam = seam::scope();
    let (root, store, key) = private_lease_fixture();
    let app = &key.checkout;
    fs::create_dir_all(app.join("src")).unwrap();
    fs::write(
        app.join("Cargo.toml"),
        r#"[package]
name = "probe"
version = "0.1.0"
edition = "2021"

[workspace]

[features]
multi = ["dep:a", "dep:b", "dep:c"]
plain = []

[dependencies]
a = { package = "shared", path = "../v1", optional = true }
b = { package = "shared", path = "../v2", optional = true }
c = { package = "shared", path = "../v3", optional = true }
"#,
    )
    .unwrap();
    fs::write(
        app.join("src/lib.rs"),
        "#[cfg(feature = \"multi\")] pub fn together() -> u32 { a::f() + b::f() + c::f() }\n",
    )
    .unwrap();
    let old = SystemTime::now() - Duration::from_hours(2);
    for i in 1..=3 {
        let dep = app.parent().unwrap().join(format!("v{i}"));
        fs::create_dir_all(dep.join("src")).unwrap();
        fs::write(
            dep.join("Cargo.toml"),
            format!("[package]\nname = \"shared\"\nversion = \"0.{i}.0\"\nedition = \"2021\"\n"),
        )
        .unwrap();
        fs::write(
            dep.join("src/lib.rs"),
            format!("pub fn f() -> u32 {{ {i} }}\n"),
        )
        .unwrap();
        backdate_tree(&dep, old, old);
    }
    backdate_tree(&app.join("src"), old, old);
    set_times(&app.join("Cargo.toml"), old, old);

    let le = lease(&store, &key, None).expect("first lease");
    let output = cargo_build(app, &le.build_dir, &["--features", "multi"], false);
    assert!(output.status.success(), "{}", text(&output.stderr));
    let units: Vec<_> = fs::read_dir(le.build_dir.join("debug/build/shared"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(units.len(), 3);
    for (i, unit) in units.iter().enumerate() {
        let older = old + Duration::from_secs(3600 + i as u64 * 60);
        backdate_tree(unit, older, older);
    }
    store.release(le, None).unwrap();

    for (i, feature) in ["multi", "plain", "multi", "plain", "multi"]
        .into_iter()
        .enumerate()
    {
        let held = lease(&store, &key, None).expect("warm lease");
        let session = prepare_with(&held.build_dir, limits()).expect("pre-build session");
        let output = cargo_build(app, &held.build_dir, &["--features", feature], false);
        let stderr = text(&output.stderr);
        assert!(output.status.success(), "{stderr}");
        if i > 1 {
            assert!(
                !stderr.contains("Compiling "),
                "{feature} should stay warm:\n{stderr}"
            );
        }
        if feature == "multi" {
            for unit in &units {
                seam::simulate_read(&unit.join("fingerprint/lib-shared"), SystemTime::now());
            }
        }
        let _ = finish_with(&held, store.control(), Some(session), limits());
        assert!(
            units.iter().all(|unit| unit.exists()),
            "{feature} dropped a co-current version"
        );
        store.release(held, None).unwrap();
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn real_cargo_1_100_v1_opt_out_slot_is_never_pruned() {
    if !toolchain_installed() {
        eprintln!("skipped: Cargo {TOOLCHAIN} is not installed");
        return;
    }
    let _seam = seam::scope();
    let (root, store, _) = private_lease_fixture();
    let v1_key = SlotKey {
        graph: None,
        checkout_artifacts: None,
        checkout: root.join("v1-checkout"),
        identity: "v1-identity".into(),
        compatibility: "v1-compat".into(),
    };
    write_project(&v1_key.checkout);

    let first = lease(&store, &v1_key, None).expect("v1 first lease");
    let out1 = cargo_build(&v1_key.checkout, &first.build_dir, &[], true);
    assert!(out1.status.success(), "{}", text(&out1.stderr));
    assert!(first.build_dir.join("debug/deps").is_dir());
    assert!(first.build_dir.join("debug/.fingerprint").is_dir());
    store.release(first, None).unwrap();

    let old = SystemTime::now() - Duration::from_hours(720);
    backdate_tree(&store.payload, old, old);

    let second = lease(&store, &v1_key, None).expect("v1 second lease");
    let session = prepare_with(&second.build_dir, limits());
    let out2 = cargo_build(&v1_key.checkout, &second.build_dir, &[], true);
    assert!(out2.status.success(), "{}", text(&out2.stderr));
    let report = finish_with(&second, store.control(), session, limits());
    assert_eq!(report.pruned_units, 0);
    assert!(second.build_dir.join("debug/deps").is_dir());
    assert!(second.build_dir.join("debug/.fingerprint").is_dir());
    store.release(second, None).unwrap();

    fs::remove_dir_all(root).unwrap();
}
