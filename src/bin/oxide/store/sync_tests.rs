//! Slow, interrupted and racing control writes (oxide#538).
//!
//! The disk is stood in for by a hook in front of every sync and rename. No
//! test here makes a real disk slow.

use super::control_io::{open_admission_file, try_admission};
use super::tests::{lease, lease_as, lease_fixture, trusted_content_origin};
use super::*;
use crate::cli::Profile;
use crate::freshness::Built;
use crate::identity::SlotKey;
use crate::process;
use crate::session_broker::{BorrowWait, PermitController as _};
use oxide_storage::disk_sync::{injection::with_hook, Operation};
use oxide_storage::lease::managed::{self, evict_idle_slot};
use oxide_storage::lease::{LedgerSlot, SlotOccupancy};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io;
use std::os::unix::net::UnixStream;
use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

/// Far longer than a free lock needs, far shorter than the reported holds.
const PROMPT: Duration = Duration::from_secs(5);

/// Take one lock as another command would, and give it straight back.
fn another_command_gets(mut take: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + PROMPT;
    loop {
        if take() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Run `operation` on a disk whose every sync is stuck until another command
/// has had the admission locks and the pool lock. Returns the syncs it made.
fn with_a_stuck_disk<T>(store: &Store, operation: impl FnOnce() -> T) -> (T, BTreeSet<String>) {
    let mut controls = vec![store.control.clone()];
    controls.extend(store.sibling.iter().map(|sibling| sibling.control.clone()));
    let pool_lock = store.pool.join("lock");
    let seen = Rc::new(RefCell::new(BTreeSet::new()));
    let blocked = Rc::new(RefCell::new(BTreeSet::new()));
    let (seeing, blocking) = (seen.clone(), blocked.clone());
    let value = with_hook(
        move |operation, name| {
            if operation == Operation::Rename {
                return Ok(());
            }
            let step = format!("{operation:?} {name}");
            let (controls, pool_lock) = (controls.clone(), pool_lock.clone());
            let prompt = std::thread::spawn(move || {
                controls.iter().all(|control| {
                    another_command_gets(|| {
                        let file = open_admission_file(control).unwrap().unwrap();
                        try_admission(control, file).unwrap().is_some()
                    })
                }) && another_command_gets(|| File::open(&pool_lock).unwrap().try_lock().is_ok())
            })
            .join()
            .unwrap();
            if !prompt {
                blocking.borrow_mut().insert(step.clone());
            }
            seeing.borrow_mut().insert(step);
            Ok(())
        },
        operation,
    );
    assert_eq!(
        *blocked.borrow(),
        BTreeSet::new(),
        "a lock waited for these"
    );
    (value, seen.take())
}

fn steps(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
}

const STATE: [&str; 2] = ["FileSync state.json", "DirectorySync control directory"];
const LEDGER: [&str; 2] = ["FileSync ledger.json", "DirectorySync pool directory"];
const ORIGIN: [&str; 2] = [
    "FileSync slot origin",
    "DirectorySync slot origins directory",
];

fn joined(groups: &[[&str; 2]]) -> BTreeSet<String> {
    steps(&groups.concat())
}

fn try_lease(store: &Store, key: &SlotKey) -> Lease {
    lease(store, key, None).expect("a slot")
}

/// A lease whose Cargo started, ran and ended.
fn finished_lease(store: &Store, key: &SlotKey) -> Lease {
    let held = try_lease(store, key);
    finish_cargo(store, &held);
    held
}

fn finish_cargo(store: &Store, held: &Lease) {
    store.mark_spawning(held).unwrap();
    let mut child = std::process::Command::new("/usr/bin/true");
    let mut group = process::start_group(&mut child).unwrap();
    store.mark_running(held, group.id).unwrap();
    assert!(process::wait_leader(&mut group).unwrap().success());
}

fn beside(root: &Path, key: &SlotKey, name: &str) -> SlotKey {
    let checkout = root.join(name);
    fs::create_dir(&checkout).unwrap();
    SlotKey {
        graph: None,
        checkout_artifacts: None,
        checkout,
        identity: key.identity.clone(),
        compatibility: key.compatibility.clone(),
    }
}

#[test]
fn another_command_gets_every_lock_while_a_command_waits_for_the_disk() {
    let (root, store, key) = lease_fixture("stuck-command");
    let (paired_root, paired, _) = lease_fixture("stuck-command-internal");
    let store = store.with_sibling(paired.control(), true);
    for fenced in [&store, &paired] {
        drop(fenced.admission().unwrap());
    }

    let (held, seen) = with_a_stuck_disk(&store, || try_lease(&store, &key));
    assert_eq!(seen, joined(&[STATE, LEDGER]));
    let ((), seen) = with_a_stuck_disk(&store, || finish_cargo(&store, &held));
    assert_eq!(seen, steps(&STATE));
    let (released, seen) = with_a_stuck_disk(&store, || {
        store.release(held, Some(trusted_content_origin(&key.checkout)))
    });
    assert_eq!(released, Ok(ReleaseDisposition::Released));
    assert_eq!(seen, joined(&[STATE, LEDGER, ORIGIN]));

    // Another checkout borrows the slot, which restamps its trusted origin.
    let other = beside(&root, &key, "other");
    let (held, seen) = with_a_stuck_disk(&store, || lease_as(&store, &other, true).unwrap());
    assert_eq!(held.shared_from.as_ref(), Some(&key.checkout));
    assert_eq!(seen, joined(&[STATE, LEDGER, ORIGIN]));
    let (unshared, seen) = with_a_stuck_disk(&store, || store.unshare(held));
    assert_eq!(unshared, Ok(()));
    assert_eq!(seen, joined(&[STATE, LEDGER, ORIGIN]));

    let held = try_lease(&store, &key);
    let (discarded, seen) = with_a_stuck_disk(&store, || store.discard(held));
    assert_eq!(discarded, Ok(()));
    let mut expected = joined(&[STATE, LEDGER]);
    expected.extend(steps(&["FileSync idle-evictions.json"]));
    assert_eq!(seen, expected);
    assert_eq!(store.ledger().unwrap().slots, [] as [LedgerSlot; 0]);

    for root in [root, paired_root] {
        fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn another_command_gets_every_lock_while_maintenance_waits_for_the_disk() {
    use barge::run::HostCapacity as _;

    let (root, store, key) = lease_fixture("stuck-maintenance");
    let held = try_lease(&store, &key);
    let slot = held.slot_id.clone();
    let (quarantined, seen) = with_a_stuck_disk(&store, || store.quarantine_lost(&held, "why"));
    assert_eq!(quarantined, Ok(()));
    assert_eq!(seen, steps(&STATE));
    drop(held);
    assert_eq!(store.load().unwrap().records[0].phase, Phase::Retired);
    assert!(evict_idle_slot(&store.pool, &slot).is_err());

    // A clean first settles the slot a dead command left behind.
    let other = beside(&root, &key, "other");
    drop(finished_lease(&store, &other));
    let mut waits = WaitAccounting::default();
    let (cleaning, seen) = with_a_stuck_disk(&store, || {
        store.begin_clean(&other.checkout, &mut waits).unwrap()
    });
    assert_eq!(seen, joined(&[STATE, LEDGER]));
    let Cleaning::Guard(guard) = cleaning else {
        panic!("the clean was interrupted");
    };
    assert!(store
        .load()
        .unwrap()
        .records
        .iter()
        .all(|record| !record.active()));
    let (cleaned, seen) = with_a_stuck_disk(&store, || {
        store.clean_running(&guard, 1 << 30)?;
        store.finish_clean(guard, &other.checkout)
    });
    assert_eq!(cleaned, Ok(1));
    assert_eq!(seen, steps(&STATE));

    let mut capacity = PlacementCapacity::default();
    capacity.set_store(store.clone());
    let (placement, seen) = with_a_stuck_disk(&store, || capacity.try_reserve());
    assert!(placement.is_some(), "{:?}", capacity.take_error());
    assert_eq!(seen, steps(&STATE));
    let ((), seen) = with_a_stuck_disk(&store, || drop(placement));
    assert_eq!(seen, steps(&STATE));
    drop(capacity);

    // A nested command borrows the permit its parent yielded.
    let mut exec = try_lease(&store, &other);
    store.yield_exec_permit(&mut exec).unwrap();
    let (peer, _open) = UnixStream::pair().unwrap();
    let permits = store.exec_permits(&exec);
    let (granted, seen) = with_a_stuck_disk(&store, || {
        permits.borrow(0, &BorrowWait::for_tests(&peer)).is_ok()
    });
    assert!(granted);
    assert_eq!(seen, steps(&STATE));
    drop(exec);
    fs::remove_dir_all(root).unwrap();
}

/// What a crash leaves: the files whose rename no directory sync had covered.
/// Losing power may put any of them back.
#[derive(Default)]
struct Disk {
    old: BTreeMap<PathBuf, Option<Vec<u8>>>,
    syncing: Option<PathBuf>,
}

impl Disk {
    fn file(store: &Store, name: &str) -> PathBuf {
        match name {
            "ledger.json" => store.pool.join(name),
            "slot origin" => store.origin_path(store.load().unwrap().records[0].id),
            name => store.control.join(name),
        }
    }

    fn before(&mut self, store: &Store, operation: Operation, name: &str) {
        if let Some(synced) = self.syncing.take() {
            self.old.retain(|path, _| path.parent() != Some(&synced));
        }
        match operation {
            Operation::Rename => {
                let path = Self::file(store, name);
                let bytes = fs::read(&path).ok();
                self.old.entry(path).or_insert(bytes);
            }
            Operation::DirectorySync => {
                self.syncing = Some(match name {
                    "pool directory" => store.pool.clone(),
                    "slot origins directory" => store.control.join("origins"),
                    _ => store.control.clone(),
                });
            }
            Operation::FileSync => {}
        }
    }

    /// Put back the unsynced files `lost` selects, one bit each.
    fn lose_power(&self, lost: u32) {
        use std::os::unix::fs::PermissionsExt as _;
        for (index, (path, bytes)) in self.old.iter().enumerate() {
            if lost & (1 << index) == 0 {
                continue;
            }
            match bytes {
                Some(bytes) => {
                    fs::write(path, bytes).unwrap();
                    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
                }
                // A later step may have removed it already.
                None => drop(fs::remove_file(path)),
            }
        }
    }
}

/// Crash `operation` before each of its syncs and renames in turn, with every
/// mix of old and new files a power loss could leave, and check that the next
/// commands settle the pool as they always did.
fn crash_everywhere(
    label: &str,
    prepare: impl Fn(&Store, &SlotKey) -> Option<Lease>,
    operation: impl Fn(&Store, &SlotKey, Option<Lease>),
) {
    let mut crash_at = 0;
    let mut lost = 0;
    loop {
        let case = format!("{label} crashed before step {crash_at}, files lost {lost:b}");
        let (root, store, key) = lease_fixture(&format!("crash-{label}-{crash_at}-{lost}"));
        let held = prepare(&store, &key);
        let disk = Rc::new(RefCell::new(Disk::default()));
        let step = Rc::new(Cell::new(0));
        let (watching, stepping, hooked) = (disk.clone(), step.clone(), store.clone());
        let hook = move |operation: Operation, name: &'static str| {
            let now = stepping.replace(stepping.get() + 1);
            if now > crash_at {
                // Nothing a dead process would not do reaches the disk.
                return Err(io::Error::other("the process is dead"));
            }
            watching.borrow_mut().before(&hooked, operation, name);
            if now == crash_at {
                // Unwinding gives up every lock, as the kernel would.
                resume_unwind(Box::new("injected crash"));
            }
            Ok(())
        };
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            with_hook(hook, || operation(&store, &key, held));
        }));
        if step.get() <= crash_at {
            outcome.unwrap_or_else(|_| panic!("{case}: failed without a crash"));
            assert!(crash_at > 4, "{case}: the operation made no disk writes");
            fs::remove_dir_all(root).unwrap();
            return;
        }
        assert!(outcome.is_err(), "{case}: a crash did not stop the command");
        let disk = disk.take();
        disk.lose_power(lost);
        settles(&store, &key, &case);
        fs::remove_dir_all(root).unwrap();
        lost += 1;
        if lost == 1 << disk.old.len() {
            lost = 0;
            crash_at += 1;
        }
    }
}

/// The checkout a record's trusted origin was built from.
fn built_from(store: &Store, record: &Record) -> Option<PathBuf> {
    match store.trusted_origin(record)? {
        Built::Content(origin) => Some(origin.checkout),
        Built::Affine(_) => None,
    }
}

/// Every file is whole, nothing is stranded, and the checkout builds again in
/// one slot.
fn settles(store: &Store, key: &SlotKey, case: &str) {
    let state = store
        .load()
        .unwrap_or_else(|error| panic!("{case}: {error}"));
    let slots = managed::snapshot(&store.pool)
        .unwrap_or_else(|error| panic!("{case}: {error}"))
        .slots;
    for slot in slots
        .iter()
        .filter(|slot| slot.state == SlotOccupancy::Held)
    {
        assert!(
            state
                .records
                .iter()
                .any(|record| record.active() && store.affinity_dir(record.id) == slot.project),
            "{case}: a held slot has no record to recover it by"
        );
    }
    for origin in state
        .records
        .iter()
        .filter_map(|record| built_from(store, record))
    {
        assert_eq!(origin, key.checkout, "{case}");
    }

    let next = try_lease(store, key);
    let slot = next.slot_id.clone();
    finish_cargo(store, &next);
    let released = store.release(next, Some(trusted_content_origin(&key.checkout)));
    assert_eq!(released, Ok(ReleaseDisposition::Released), "{case}");
    let slots = store.ledger().unwrap().slots;
    assert_eq!(slots.len(), 1, "{case}");
    assert_eq!(slots[0].slot_id, slot, "{case}");
    assert_eq!(slots[0].state, SlotOccupancy::Idle, "{case}");
    let state = store.load().unwrap();
    assert_eq!(state.records.len(), 1, "{case}");
    assert_eq!(state.records[0].phase, Phase::Idle, "{case}");
    assert!(state.tickets.is_empty(), "{case}");
    assert!(store.trusted_origin(&state.records[0]).is_some(), "{case}");
    managed::settle_pending_evictions(&store.pool).unwrap();
    assert_eq!(try_lease(store, key).slot_id, slot, "{case}");
}

fn built_once(store: &Store, key: &SlotKey) {
    let held = finished_lease(store, key);
    store
        .release(held, Some(trusted_content_origin(&key.checkout)))
        .unwrap();
}

#[test]
fn a_crash_anywhere_in_a_release_recovers() {
    crash_everywhere(
        "release",
        |store, key| {
            built_once(store, key);
            Some(finished_lease(store, key))
        },
        |store, key, held| {
            store
                .release(held.unwrap(), Some(trusted_content_origin(&key.checkout)))
                .unwrap();
        },
    );
}

#[test]
fn a_crash_anywhere_in_a_first_lease_recovers() {
    crash_everywhere(
        "first-lease",
        |_, _| None,
        |store, key, _| drop(try_lease(store, key)),
    );
}

#[test]
fn a_crash_anywhere_in_a_warm_lease_recovers() {
    crash_everywhere(
        "warm-lease",
        |store, key| {
            built_once(store, key);
            None
        },
        |store, key, _| drop(try_lease(store, key)),
    );
}

#[test]
fn a_crash_anywhere_in_a_discard_recovers() {
    crash_everywhere(
        "discard",
        |store, key| {
            built_once(store, key);
            Some(try_lease(store, key))
        },
        |store, _, held| store.discard(held.unwrap()).unwrap(),
    );
}

#[test]
fn a_crash_anywhere_in_a_recovery_recovers() {
    crash_everywhere(
        "recovery",
        |store, key| {
            built_once(store, key);
            drop(finished_lease(store, key));
            None
        },
        |store, _, _| {
            let (state, stamp) = store.stamped_writer_state().unwrap();
            assert!(store.recover_for_slot(&state, stamp.as_ref()).unwrap());
        },
    );
}

/// The slower of two releases holds a staged file when the other publishes. It
/// must prepare again: its staged copy still shows the other slot in use.
#[test]
fn a_staged_release_never_overwrites_a_newer_one() {
    for file in ["ledger.json", "slot origin", "state.json"] {
        let (root, store, key) = lease_fixture("racing-releases");
        let other_key = beside(&root, &key, "other");
        let slower = finished_lease(&store, &key);
        let faster = finished_lease(&store, &other_key);
        assert_ne!(slower.slot_id, faster.slot_id);
        let (slower_id, faster_id) = (slower.record_id(), faster.record_id());

        let faster = RefCell::new(Some(faster));
        let racing = store.clone();
        let origin = trusted_content_origin(&other_key.checkout);
        let hook = move |operation: Operation, name: &'static str| {
            if operation == Operation::FileSync && name == file {
                if let Some(faster) = faster.take() {
                    racing.release(faster, Some(origin.clone())).unwrap();
                }
            }
            Ok(())
        };
        with_hook(hook, || {
            store
                .release(slower, Some(trusted_content_origin(&key.checkout)))
                .unwrap();
        });

        let slots = store.ledger().unwrap().slots;
        assert_eq!(slots.len(), 2);
        assert!(slots.iter().all(|slot| slot.state == SlotOccupancy::Idle));
        let state = store.load().unwrap();
        assert!(state
            .records
            .iter()
            .all(|record| record.phase == Phase::Idle));
        let origin_of = |id: u64| {
            let record = state.records.iter().find(|record| record.id == id);
            built_from(&store, record.unwrap())
        };
        assert_eq!(origin_of(faster_id), Some(other_key.checkout), "{file}");
        assert_eq!(origin_of(slower_id), Some(key.checkout), "{file}");
        fs::remove_dir_all(root).unwrap();
    }
}

/// `oxide clean --slots` reports a slot as retired, and forgets its record, when
/// another open finishes the eviction first.
#[test]
fn a_slot_clean_counts_an_eviction_another_command_finished() {
    let (root, store, key) = lease_fixture("raced-slot-clean");
    built_once(&store, &key);
    let (pool, raced) = (store.pool.clone(), Cell::new(false));
    let hook = move |operation: Operation, name: &'static str| {
        if operation == Operation::FileSync && name == "ledger.json" && !raced.replace(true) {
            assert_eq!(
                managed::prepare_pool(&pool).unwrap().slots,
                [] as [LedgerSlot; 0]
            );
        }
        Ok(())
    };
    let reach = Reach {
        removable: false,
        away: None,
    };
    let clean = with_hook(hook, || store.retire_in(&key.checkout, false, reach)).unwrap();
    assert_eq!(clean.retired.len(), 1);
    assert_eq!(clean.kept, []);
    assert_eq!(store.load().unwrap().records, []);
    fs::remove_dir_all(root).unwrap();
}

/// Wait for a slot as a command does: keep one ticket and poll.
fn queued_lease(store: &Store, key: &SlotKey) -> Lease {
    let (ticket, _lock) = store.register_ticket().unwrap();
    loop {
        let attempt = store.attempt(ticket, key, Profile::Quick, Some(16), false, None);
        if let Ok(held) = attempt.unwrap() {
            return held;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn concurrent_commands_lose_no_update() {
    const COMMANDS: usize = 6;
    const ROUNDS: usize = 8;

    let (root, store, key) = lease_fixture("concurrent-commands");
    std::thread::scope(|scope| {
        for index in 0..COMMANDS {
            let key = beside(&root, &key, &format!("checkout-{index}"));
            let store = &store;
            scope.spawn(move || {
                let mut slot = None;
                for _ in 0..ROUNDS {
                    let held = queued_lease(store, &key);
                    assert_eq!(*slot.get_or_insert(held.slot_id.clone()), held.slot_id);
                    store.mark_spawning(&held).unwrap();
                    store
                        .release(held, Some(trusted_content_origin(&key.checkout)))
                        .unwrap();
                }
            });
        }
    });
    let state = store.load().unwrap();
    assert_eq!(state.records.len(), COMMANDS);
    assert!(state.tickets.is_empty());
    for record in &state.records {
        assert_eq!(record.phase, Phase::Idle);
        assert_eq!(built_from(&store, record), record.checkout);
    }
    let slots = store.ledger().unwrap().slots;
    assert_eq!(slots.len(), COMMANDS);
    assert!(slots.iter().all(|slot| slot.state == SlotOccupancy::Idle));
    fs::remove_dir_all(root).unwrap();
}

/// A write that must stay under admission still says what it waited for.
#[test]
fn a_long_hold_names_the_slow_file_without_a_path() {
    let (root, store, _key) = lease_fixture("named-hold");
    drop(store.admission().unwrap());
    let state = store.load().unwrap();
    let slow = |operation: Operation, name: &'static str| {
        if operation == Operation::DirectorySync && name == "control directory" {
            std::thread::sleep(Duration::from_millis(2_100));
        }
        Ok(())
    };
    with_hook(slow, || {
        let _admission = store.admission().unwrap();
        store.save(&state).unwrap();
    });
    let recorded = fs::read_to_string(store.control.join("admission-long-holds.json")).unwrap();
    let recorded: serde_json::Value = serde_json::from_str(&recorded).unwrap();
    let text = recorded.to_string();
    assert!(text.contains(r#""operation":"directory sync""#), "{text}");
    assert!(text.contains(r#""file":"control directory""#), "{text}");
    assert!(!text.contains(&*root.to_string_lossy()), "{text}");
    fs::remove_dir_all(root).unwrap();
}
