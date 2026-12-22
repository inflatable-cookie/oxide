//! A slot's stale-unit records go with the slot, and leftovers of slots the
//! ledger no longer holds are swept in bounded batches. Every fixture pool is
//! under the task's test scratch.

use super::slots::Reach;
use super::tests::{lease_as, lease_fixture, trusted_content_origin};
use super::*;
use crate::unit_records::{sweep_with, Limits};
use std::fs;
use std::path::PathBuf;
use std::time::Duration;

const INTERNAL: Reach<'static> = Reach {
    removable: false,
    away: None,
};

fn units_dir(store: &Store) -> PathBuf {
    let dir = store.control().join(crate::cargo_prune::UNITS_DIR);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_records(store: &Store, slot_id: &str) {
    let dir = units_dir(store);
    fs::write(dir.join(format!("{slot_id}.json")), b"{}").unwrap();
    fs::write(dir.join(format!("{slot_id}.complete")), b"x\n").unwrap();
}

fn has_records(store: &Store, slot_id: &str) -> [bool; 2] {
    let dir = units_dir(store);
    ["json", "complete"].map(|ext| dir.join(format!("{slot_id}.{ext}")).exists())
}

/// Record files and unfamiliar names, not the sweep's own cursor.
fn names(store: &Store) -> usize {
    fs::read_dir(units_dir(store))
        .unwrap()
        .filter(|entry| entry.as_ref().unwrap().file_name() != ".sweep-cursor")
        .count()
}

/// Build a slot for a fresh checkout directory and release it.
fn build(store: &Store, key: &crate::identity::SlotKey, root: &Path, name: &str) -> String {
    let dir = root.join(name);
    fs::create_dir(&dir).unwrap();
    let key = crate::identity::SlotKey {
        graph: None,
        checkout_artifacts: None,
        checkout: dir.clone(),
        identity: key.identity.clone(),
        compatibility: key.compatibility.clone(),
    };
    let lease = lease_as(store, &key, false).expect("lease");
    let slot_id = lease.slot_id.clone();
    store
        .release(lease, Some(trusted_content_origin(&dir)))
        .unwrap();
    slot_id
}

fn set_next_slot(store: &Store, next: u64) {
    let path = store.pool.join("ledger.json");
    let mut ledger: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    ledger["next_slot"] = next.into();
    fs::write(&path, serde_json::to_vec(&ledger).unwrap()).unwrap();
}

fn limits(deletions: usize) -> Limits {
    Limits {
        ids: 100_000,
        deletions,
        elapsed: Duration::from_secs(60),
    }
}

#[test]
fn retiring_a_slot_removes_both_of_its_unit_records() {
    let (root, store, key) = lease_fixture("unit-records-clean");
    let gone = build(&store, &key, &root, "a");
    let kept = build(&store, &key, &root, "b");
    write_records(&store, &gone);
    write_records(&store, &kept);

    let clean = store.retire_in(&root.join("a"), false, INTERNAL).unwrap();
    assert_eq!(clean.retired.len(), 1);
    assert_eq!(has_records(&store, &gone), [false, false]);
    assert_eq!(has_records(&store, &kept), [true, true]);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn discarding_an_untrusted_slot_removes_both_of_its_unit_records() {
    let (root, store, key) = lease_fixture("unit-records-discard");
    let lease = lease_as(&store, &key, false).expect("lease");
    let slot_id = lease.slot_id.clone();
    write_records(&store, &slot_id);
    store.discard(lease).unwrap();
    assert_eq!(has_records(&store, &slot_id), [false, false]);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_sweep_removes_only_records_of_slots_the_ledger_dropped() {
    use std::os::unix::fs::symlink;
    let (root, store, key) = lease_fixture("unit-records-sweep");
    let live = build(&store, &key, &root, "a");
    set_next_slot(&store, 50);
    for id in ["2", "17", "49"] {
        write_records(&store, id);
    }
    write_records(&store, &live);
    // Not yet allocated, unfamiliar names, a temporary file and a symlink.
    write_records(&store, "50");
    write_records(&store, "9000");
    let dir = units_dir(&store);
    let outside = root.join("outside");
    fs::write(&outside, b"keep").unwrap();
    symlink(&outside, dir.join("3.json")).unwrap();
    for stray in [
        "notes.txt",
        "007.json",
        "5.json.tmp-1-1",
        ".6.complete.tmp.1",
    ] {
        fs::write(dir.join(stray), b"keep").unwrap();
    }

    assert_eq!(
        sweep_with(&store.pool, store.control(), limits(100), || {}),
        6
    );
    for id in ["2", "17", "49"] {
        assert_eq!(has_records(&store, id), [false, false], "slot {id}");
    }
    for id in [live.as_str(), "50", "9000"] {
        assert_eq!(has_records(&store, id), [true, true], "slot {id}");
    }
    assert!(dir.join("3.json").symlink_metadata().is_ok());
    assert_eq!(fs::read(&outside).unwrap(), b"keep");
    for stray in [
        "notes.txt",
        "007.json",
        "5.json.tmp-1-1",
        ".6.complete.tmp.1",
    ] {
        assert!(dir.join(stray).exists(), "{stray}");
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn thousands_of_leftovers_empty_over_several_sweeps() {
    let (root, store, key) = lease_fixture("unit-records-batches");
    let live = build(&store, &key, &root, "a");
    set_next_slot(&store, 2_000);
    for id in 2..2_000 {
        write_records(&store, &id.to_string());
    }
    write_records(&store, &live);
    assert_eq!(names(&store), 2 * 1_998 + 2);

    let mut passes = 0;
    while names(&store) > 2 {
        let before = names(&store);
        let deleted = sweep_with(&store.pool, store.control(), limits(500), || {});
        passes += 1;
        assert!(deleted > 0 && deleted <= 500, "pass {passes}: {deleted}");
        assert_eq!(names(&store), before - deleted);
    }
    assert_eq!(passes, 8, "3,996 leftovers at 500 a pass");
    assert_eq!(has_records(&store, &live), [true, true]);
    assert_eq!(names(&store), 2);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_slot_created_during_the_sweep_keeps_its_records() {
    let (root, store, key) = lease_fixture("unit-records-created");
    let live = build(&store, &key, &root, "a");
    set_next_slot(&store, 500);
    write_records(&store, &live);
    for id in 2..500 {
        write_records(&store, &id.to_string());
    }
    let mut created = None;
    let deleted = sweep_with(&store.pool, store.control(), limits(10_000), || {
        // A new slot arrives after the ledger was read and writes its records
        // before the directory is scanned.
        let slot = build(&store, &key, &root, "b");
        write_records(&store, &slot);
        created = Some(slot);
    });
    let created = created.expect("the slot was created");
    assert_eq!(created, "500", "the new slot takes the next ID");
    assert_eq!(deleted, 2 * 498);
    assert_eq!(has_records(&store, &created), [true, true]);
    assert_eq!(has_records(&store, &live), [true, true]);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn an_unreadable_ledger_deletes_nothing() {
    let (root, store, key) = lease_fixture("unit-records-unreadable");
    let _live = build(&store, &key, &root, "a");
    set_next_slot(&store, 50);
    write_records(&store, "2");
    let ledger = store.pool.join("ledger.json");
    let good = fs::read(&ledger).unwrap();
    fs::write(&ledger, b"not json").unwrap();
    assert_eq!(
        sweep_with(&store.pool, store.control(), limits(100), || {}),
        0
    );
    assert_eq!(has_records(&store, "2"), [true, true]);
    // The same directory sweeps once the ledger reads again.
    fs::write(&ledger, good).unwrap();
    assert_eq!(
        sweep_with(&store.pool, store.control(), limits(100), || {}),
        2
    );
    fs::remove_dir_all(root).unwrap();
}

/// Entries a sweep keeps never hide the stale records past them: the sweep
/// probes slot IDs from a saved position, so nothing is replayed.
#[test]
fn a_large_retained_set_does_not_hide_stale_records() {
    let (root, store, key) = lease_fixture("unit-records-retained");
    let live = build(&store, &key, &root, "a");
    set_next_slot(&store, 5_000);
    write_records(&store, &live);
    let dir = units_dir(&store);
    // Entries every sweep keeps: unfamiliar names and records of IDs not yet
    // allocated, many more than one sweep probes.
    for n in 0..300 {
        fs::write(dir.join(format!("unknown-{n}.txt")), b"keep").unwrap();
    }
    for id in 5_000..5_100 {
        write_records(&store, &id.to_string());
    }
    for id in 4_000..4_100 {
        write_records(&store, &id.to_string());
    }
    let limits = Limits {
        ids: 50,
        deletions: 1_000,
        elapsed: Duration::from_secs(60),
    };
    let mut total = 0;
    let mut passes = 0;
    while passes == 0 || dir.join(".sweep-cursor").exists() {
        passes += 1;
        assert!(passes <= 100, "{total} of 200 after {passes} sweeps");
        total += sweep_with(&store.pool, store.control(), limits, || {});
    }
    assert_eq!(total, 200);
    assert_eq!(passes, 100, "4,999 IDs at 50 a sweep");
    assert_eq!(has_records(&store, &live), [true, true]);
    assert_eq!(names(&store), 300 + 200 + 2);
    fs::remove_dir_all(root).unwrap();
}

/// A sweep that has no time left still probes one ID and moves on, so spent
/// time never leaves the same position to be retried for ever.
#[test]
fn a_sweep_with_no_time_left_still_advances() {
    let (root, store, key) = lease_fixture("unit-records-no-time");
    let live = build(&store, &key, &root, "a");
    set_next_slot(&store, 200);
    write_records(&store, &live);
    for id in 150..170 {
        write_records(&store, &id.to_string());
    }
    let dir = units_dir(&store);
    let limits = Limits {
        ids: 100_000,
        deletions: 1_000,
        elapsed: Duration::from_nanos(1),
    };
    let mut total = 0;
    let mut passes = 0;
    while passes == 0 || dir.join(".sweep-cursor").exists() {
        passes += 1;
        assert!(passes <= 200, "{total} of 40 after {passes} sweeps");
        total += sweep_with(&store.pool, store.control(), limits, || {});
    }
    assert_eq!(total, 40);
    assert_eq!(has_records(&store, &live), [true, true]);
    fs::remove_dir_all(root).unwrap();
}
