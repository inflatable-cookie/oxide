//! Smoke test for Oxide's [`Area::sweep_trash`] wrapper.
//!
//! Barge owns the lock-releasing trash sweep and proves the mid-deletion hold
//! invariant deterministically in
//! `barge::trash::tests::a_hold_can_be_taken_while_a_sweep_deletes`. This test
//! verifies Oxide's wrapper deletes and reports a renamed entry on a small
//! tree and leaves a surviving root holdable afterwards.

use std::fs;
use std::sync::Arc;

mod common;
use barge::{FakeOs, ManualClock, Mode};
use common::TempDir;
use oxide_storage::storage::{AreaConfig, Storage, POOL_AREA};

#[test]
fn sweep_deletes_renamed_entry_and_survivor_remains_holdable() {
    let temp = TempDir::new("sweep-smoke").unwrap();
    let mount = temp.path().join("mount");
    fs::create_dir(&mount).unwrap();
    let storage = Storage::open_with(
        temp.path().join("state"),
        Arc::new(FakeOs::with_volume(
            &mount,
            "8E4A5C1D-0000-4000-8000-00000000BEEF",
            100 << 30,
        )),
        Arc::new(ManualClock::new(1_000)),
    )
    .unwrap();
    let area = storage
        .declare(
            &AreaConfig::new("Builds", &mount, POOL_AREA)
                .folder("oxide-pool/slots")
                .floor_bytes(0),
        )
        .unwrap();
    let doomed = area.create_root("doomed").unwrap();
    let survivor = area.create_root("survivor").unwrap();
    let build = doomed.path.join("build");
    fs::create_dir(&build).unwrap();
    fs::write(build.join("artifact.bin"), b"x").unwrap();

    let trash = doomed.path.parent().unwrap().join(".trash");
    fs::create_dir_all(&trash).unwrap();
    let entry = trash.join("doomed");
    fs::rename(&doomed.path, &entry).unwrap();

    let report = area.sweep_trash().unwrap();
    assert_eq!(report.deleted.len(), 1);
    assert_eq!(report.deleted[0].path, entry);
    assert!(report.kept.is_empty(), "{:?}", report.kept);
    assert!(!entry.exists());

    let hold = area.hold(&survivor.id, Mode::Exclusive).unwrap();
    assert!(survivor.path.is_dir());
    drop(hold);
}
