//! `oxide clean --slots` end to end: a dry run changes nothing, the real run
//! retires the checkout's only idle slot, and the target is left alone.

use super::{fake_cargo, private_env, Scratch};
use serde_json::Value;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Output;

fn setup_fake_project(root: &Path) -> PathBuf {
    let app = root.join("app");
    fs::create_dir_all(app.join("src")).unwrap();
    let manifest = app.join("Cargo.toml");
    fs::write(
        &manifest,
        "[package]\nname = \"clean-slots-app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[workspace]\n",
    )
    .unwrap();
    fs::write(app.join("src/lib.rs"), "pub fn ok() {}\n").unwrap();

    let (bin, _log) = fake_cargo(root, &manifest);
    let kache = bin.join("kache");
    fs::write(&kache, "#!/bin/sh\nexec \"$@\"\n").unwrap();
    fs::set_permissions(&kache, fs::Permissions::from_mode(0o755)).unwrap();
    bin
}

fn run_oxide(root: &Path, bin: &Path, args: &[&str]) -> Output {
    private_env(root, bin, &root.join("pool"))
        .current_dir(root.join("app"))
        .env("OXIDE_POOL_CREATE", "1")
        .env("OXIDE_POOL_CAP", "512MiB")
        .env("OXIDE_TASK_SCRATCH_ROOT", root)
        .args(args)
        .output()
        .unwrap()
}

/// The slot rows the pool's ledger holds.
fn ledger_slots(root: &Path) -> usize {
    let bytes = fs::read(root.join("pool/ledger.json")).unwrap();
    let ledger: Value = serde_json::from_slice(&bytes).unwrap();
    ledger["slots"].as_array().map_or(0, Vec::len)
}

#[test]
fn clean_slots_dry_run_changes_nothing_and_the_real_run_retires_the_only_slot() {
    let scratch = Scratch::new("clean-slots");
    let root = scratch.path();
    let bin = setup_fake_project(root);

    let built = run_oxide(root, &bin, &["build", "--release"]);
    assert!(
        built.status.success(),
        "{}",
        String::from_utf8_lossy(&built.stderr)
    );
    assert_eq!(ledger_slots(root), 1, "the build should leave one slot");
    // The target may be an owned link rather than a directory, so compare what
    // is there before and after instead of assuming its shape.
    let target = root.join("app/target");
    let target_before = fs::symlink_metadata(&target).is_ok();

    let dry = run_oxide(root, &bin, &["clean", "--slots", "--dry-run"]);
    let dry_stdout = String::from_utf8_lossy(&dry.stdout);
    assert!(
        dry.status.success(),
        "{}",
        String::from_utf8_lossy(&dry.stderr)
    );
    assert!(dry_stdout.contains("would retire slot"), "{dry_stdout}");
    assert_eq!(ledger_slots(root), 1, "a dry run removed a slot");

    let real = run_oxide(root, &bin, &["clean", "--slots"]);
    let real_stderr = String::from_utf8_lossy(&real.stderr);
    assert!(real.status.success(), "{real_stderr}");
    assert!(real_stderr.contains("retired 1 slot(s)"), "{real_stderr}");
    assert_eq!(ledger_slots(root), 0, "the slot was not retired");
    assert_eq!(
        fs::symlink_metadata(&target).is_ok(),
        target_before,
        "--slots must leave the target alone"
    );
}

#[test]
fn clean_slots_refuses_target_selection_flags_before_touching_anything() {
    let scratch = Scratch::new("clean-slots-refuse");
    let root = scratch.path();
    let bin = setup_fake_project(root);

    let refused = run_oxide(root, &bin, &["clean", "--slots", "-p", "clean-slots-app"]);
    assert!(!refused.status.success());
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(stderr.contains("--slots"), "{stderr}");
    assert!(!root.join("pool").exists(), "a refused flag created a pool");
}
