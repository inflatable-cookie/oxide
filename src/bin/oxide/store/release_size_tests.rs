//! What a release records in Barge for the slot's root, and that Barge does not
//! walk a root Oxide has just measured.
//!
//! Barge's walk counter is private to its own tests. These tests write to the
//! slot between Oxide's walk and the release instead: a size that includes the
//! late file can only come from a second walk, by Barge.

use super::tests::{acquire_fixture_lease, private_lease_fixture};
use super::{fs, Backend, Lease, PathBuf, Store};
use crate::store::ReleaseDisposition;
use std::cell::RefCell;

thread_local! {
    static AFTER_SIZING: RefCell<Option<Box<dyn FnOnce()>>> = const { RefCell::new(None) };
}

/// Runs once the release has measured the slot, before it takes admission.
pub(super) fn after_sizing() {
    if let Some(hook) = AFTER_SIZING.take() {
        hook();
    }
}

struct Root {
    path: PathBuf,
    id: String,
}

impl Root {
    fn of(lease: &Lease) -> Self {
        Self {
            path: lease.build_dir.parent().unwrap().to_path_buf(),
            id: lease.root_hold.as_ref().unwrap().root_id().to_owned(),
        }
    }

    fn barge_dir(&self) -> PathBuf {
        self.path.parent().unwrap().join(".barge")
    }

    /// The exact size Barge holds for this root, if it has one.
    fn recorded(&self) -> Option<u64> {
        let record = self.barge_dir().join(format!("activity/{}.json", self.id));
        let record: serde_json::Value = serde_json::from_slice(&fs::read(record).unwrap()).unwrap();
        record["root_bytes"].as_u64()
    }

    /// Whether another command could take this root now.
    fn is_free(&self) -> bool {
        let lock = self.barge_dir().join(format!("locks/{}.lock", self.id));
        fs::File::open(lock).unwrap().try_lock().is_ok()
    }

    /// Write one file after Oxide's walk, while the slot must still be held.
    fn write_after_sizing(&self) {
        let root = Self {
            path: self.path.clone(),
            id: self.id.clone(),
        };
        AFTER_SIZING.set(Some(Box::new(move || {
            assert!(
                !root.is_free(),
                "the slot is held until its state is recorded"
            );
            fs::write(root.path.join("build/late"), vec![b'l'; 300_000]).unwrap();
        })));
    }
}

fn leased() -> (PathBuf, Store, Lease, Root) {
    let (dir, store, key) = private_lease_fixture();
    let lease = acquire_fixture_lease(&store, &key);
    fs::write(lease.build_dir.join("artifact"), vec![b'x'; 10_000]).unwrap();
    let root = Root::of(&lease);
    (dir, store, lease, root)
}

fn measured(root: &Root) -> u64 {
    let size = barge::root::tree_bytes(&root.path);
    assert!(!size.approximate);
    size.bytes
}

#[test]
fn a_normal_closeout_records_the_measured_size_without_a_barge_walk() {
    let (dir, store, lease, root) = leased();
    let before = measured(&root);
    root.write_after_sizing();
    assert_eq!(
        store.release_finished(lease, None),
        Ok(ReleaseDisposition::Released)
    );
    assert_eq!(root.recorded(), Some(before));
    assert!(measured(&root) > before, "the late file is on disk");
    assert!(root.is_free());
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_removable_closeout_records_the_size_measured_beside_the_flush() {
    let (dir, mut store, lease, root) = leased();
    store.backend = Backend::ApfsVolume;
    let before = measured(&root);
    root.write_after_sizing();
    let flushed = std::cell::Cell::new(false);
    let released = store.release_with_flush(
        lease,
        None,
        super::release::ReleaseKind::FinishedChild,
        |_| {
            assert!(!root.is_free(), "the slot is held across its flush");
            flushed.set(true);
            Ok(std::time::Duration::ZERO)
        },
    );
    assert_eq!(released, Ok(ReleaseDisposition::Released));
    assert!(flushed.get());
    assert_eq!(root.recorded(), Some(before));
    assert!(root.is_free());
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_refused_share_records_the_measured_size() {
    let (dir, store, lease, root) = leased();
    let before = measured(&root);
    store.unshare(lease).unwrap();
    assert_eq!(root.recorded(), Some(before));
    assert!(root.is_free());
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_walk_oxide_could_not_finish_leaves_the_measuring_to_barge() {
    let (dir, store, lease, root) = leased();
    // Past Oxide's depth limit and inside Barge's.
    let mut deep = lease.build_dir.clone();
    for _ in 0..=oxide_storage::inventory::DEFAULT_MAX_DEPTH {
        deep.push("d");
    }
    fs::create_dir_all(&deep).unwrap();
    fs::write(deep.join("file"), vec![b'd'; 5000]).unwrap();
    let before = measured(&root);
    root.write_after_sizing();
    assert_eq!(
        store.release_finished(lease, None),
        Ok(ReleaseDisposition::Released)
    );
    assert!(measured(&root) > before);
    assert_eq!(
        root.recorded(),
        Some(measured(&root)),
        "Barge measured the root itself"
    );
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn an_unreadable_folder_is_never_recorded_as_an_exact_size() {
    use std::os::unix::fs::PermissionsExt;

    let (dir, store, lease, root) = leased();
    let closed = lease.build_dir.join("closed");
    fs::create_dir(&closed).unwrap();
    fs::set_permissions(&closed, fs::Permissions::from_mode(0o000)).unwrap();
    let released = store.release_finished(lease, None);
    let recorded = root.recorded();
    fs::set_permissions(&closed, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(released, Ok(ReleaseDisposition::Released));
    assert_eq!(recorded, None);
    fs::remove_dir_all(dir).unwrap();
}
