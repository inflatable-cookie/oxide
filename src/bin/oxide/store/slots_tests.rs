//! `oxide clean --slots` against real ledger slots in a fixture pool. Every
//! fixture lives under the task's test scratch, never the live pool.

use super::slots::{set_pass_pause, Reach, SlotClean};
use super::tests::{hold_slot_barge_externally, lease_as, lease_fixture, trusted_content_origin};
use super::*;
use crate::freshness::Built;
use crate::identity::{self, SlotKey};
use crate::removable::{DriveMode, Registration, REGISTRATION_VERSION};
use oxide_storage::lease::managed::init_budget_pool;
use oxide_storage::lease::MANAGED_NAME;
use serde_json::json;
use std::fs;
use std::path::PathBuf;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

/// The internal pool, which every fixture pool is reached as in these tests.
const INTERNAL: Reach<'static> = Reach {
    removable: false,
    away: None,
};

fn key_for(base: &SlotKey, dir: &Path) -> SlotKey {
    SlotKey {
        graph: None,
        checkout_artifacts: None,
        checkout: dir.to_path_buf(),
        identity: base.identity.clone(),
        compatibility: base.compatibility.clone(),
    }
}

fn checkout_dir(root: &Path, name: &str) -> PathBuf {
    let dir = root.join(name);
    fs::create_dir(&dir).unwrap();
    dir
}

/// Lease a slot for `dir` (sharing an idle trusted one when `share`), then
/// release it with `origin`. Returns the slot ID.
fn build_in(
    store: &Store,
    base: &SlotKey,
    dir: &Path,
    share: bool,
    origin: Option<Built>,
) -> String {
    let lease = lease_as(store, &key_for(base, dir), share).expect("lease");
    let slot_id = lease.slot_id.clone();
    store.release(lease, origin).unwrap();
    slot_id
}

fn ledger_ids(store: &Store) -> Vec<String> {
    let mut ids: Vec<String> = store
        .ledger()
        .unwrap()
        .slots
        .into_iter()
        .map(|slot| slot.slot_id)
        .collect();
    ids.sort();
    ids
}

fn retired_ids(clean: &SlotClean) -> Vec<&str> {
    clean.retired.iter().map(|r| r.slot_id.as_str()).collect()
}

fn kept_reason<'a>(clean: &'a SlotClean, slot_id: &str) -> &'a str {
    clean
        .kept
        .iter()
        .find(|kept| kept.slot_id == slot_id)
        .map_or_else(
            || panic!("slot {slot_id} was not kept: {clean:?}"),
            |kept| kept.reason.as_str(),
        )
}

#[test]
fn a_checkouts_own_slot_retires_and_another_checkouts_slot_stays() {
    let (root, store, key) = lease_fixture("slots-own");
    let a = checkout_dir(&root, "a");
    let b = checkout_dir(&root, "b");
    let slot_a = build_in(&store, &key, &a, false, Some(trusted_content_origin(&a)));
    let slot_b = build_in(&store, &key, &b, false, Some(trusted_content_origin(&b)));
    assert_ne!(slot_a, slot_b);

    // A dry run decides and reports, and changes nothing.
    let plan = store.retire_in(&a, true, INTERNAL).unwrap();
    assert_eq!(
        plan.retired
            .iter()
            .map(|r| r.slot_id.as_str())
            .collect::<Vec<_>>(),
        [slot_a.as_str()]
    );
    assert!(
        plan.kept.iter().all(|kept| kept.slot_id != slot_b),
        "another checkout's slot was reported: {plan:?}"
    );
    assert_eq!(ledger_ids(&store).len(), 2, "dry run removed a slot");

    let clean = store.retire_in(&a, false, INTERNAL).unwrap();
    assert_eq!(
        clean
            .retired
            .iter()
            .map(|r| r.slot_id.as_str())
            .collect::<Vec<_>>(),
        [slot_a.as_str()]
    );
    assert_eq!(ledger_ids(&store), [slot_b]);
    let state = store.load().unwrap();
    assert!(
        state
            .records
            .iter()
            .all(|record| record.checkout.as_deref() != Some(a.as_path())),
        "the retired slot's record outlived it"
    );
    assert!(state
        .records
        .iter()
        .any(|record| record.checkout.as_deref() == Some(b.as_path())));
}

#[test]
fn a_slot_another_checkout_borrowed_stays_even_though_it_returned() {
    let (root, store, key) = lease_fixture("slots-borrowed");
    let a = checkout_dir(&root, "a");
    let b = checkout_dir(&root, "b");
    let slot_a = build_in(&store, &key, &a, false, Some(trusted_content_origin(&a)));

    // B borrows A's idle slot, compiles, and releases. A's affinity is restored
    // but the origin now names B.
    let lease = lease_as(&store, &key_for(&key, &b), true).expect("borrow A's slot");
    assert_eq!(lease.slot_id, slot_a);
    store
        .release(lease, Some(trusted_content_origin(&b)))
        .unwrap();

    let clean = store.retire_in(&a, false, INTERNAL).unwrap();
    assert_eq!(
        retired_ids(&clean),
        Vec::<&str>::new(),
        "retired a slot B used: {clean:?}"
    );
    // The ledger now names only B, so A's clean neither reports nor retires it.
    assert!(
        clean.kept.iter().all(|kept| kept.slot_id != slot_a),
        "reported a slot no record ties to A: {clean:?}"
    );
    assert_eq!(ledger_ids(&store), [slot_a]);
}

#[test]
fn a_held_slot_is_kept_and_its_lease_survives() {
    let (root, store, key) = lease_fixture("slots-held");
    let a = checkout_dir(&root, "a");
    let slot_a = build_in(&store, &key, &a, false, Some(trusted_content_origin(&a)));

    let lease = lease_as(&store, &key_for(&key, &a), true).expect("hold A's slot");
    assert_eq!(lease.slot_id, slot_a);
    let clean = store.retire_in(&a, false, INTERNAL).unwrap();
    assert_eq!(retired_ids(&clean), Vec::<&str>::new());
    assert_eq!(kept_reason(&clean, &slot_a), "held by a command");
    assert_eq!(ledger_ids(&store), [slot_a]);
    store
        .release(lease, Some(trusted_content_origin(&a)))
        .unwrap();
}

#[test]
fn a_barge_held_slot_is_refused_by_eviction_then_retires_once_free() {
    let (root, store, key) = lease_fixture("slots-barge");
    let a = checkout_dir(&root, "a");
    let slot_a = build_in(&store, &key, &a, false, Some(trusted_content_origin(&a)));

    let hold = hold_slot_barge_externally(&store, &slot_a);
    let refused = store.retire_in(&a, false, INTERNAL).unwrap();
    assert_eq!(retired_ids(&refused), Vec::<&str>::new());
    assert!(
        kept_reason(&refused, &slot_a).contains("Barge hold"),
        "{refused:?}"
    );
    assert_eq!(ledger_ids(&store), [slot_a]);

    drop(hold);
    let retired = store.retire_in(&a, false, INTERNAL).unwrap();
    assert_eq!(retired.retired.len(), 1);
    assert_eq!(ledger_ids(&store), Vec::<String>::new());
}

#[test]
fn a_slot_without_a_trusted_origin_is_kept_not_guessed() {
    let (root, store, key) = lease_fixture("slots-untrusted");
    let a = checkout_dir(&root, "a");
    let slot_a = build_in(&store, &key, &a, false, None);

    let clean = store.retire_in(&a, false, INTERNAL).unwrap();
    assert_eq!(retired_ids(&clean), Vec::<&str>::new());
    assert!(
        kept_reason(&clean, &slot_a).contains("no trusted compile origin"),
        "{clean:?}"
    );
    assert_eq!(ledger_ids(&store), [slot_a]);
}

#[test]
fn an_affinity_cleared_by_clean_still_retires_on_its_own_origin() {
    let (root, store, key) = lease_fixture("slots-cleared");
    let a = checkout_dir(&root, "a");
    let slot_a = build_in(&store, &key, &a, false, Some(trusted_content_origin(&a)));

    // `oxide clean` drops the affinity; the origin still names A.
    let mut state = store.load().unwrap();
    for record in &mut state.records {
        record.checkout = None;
    }
    store.save(&state).unwrap();

    let clean = store.retire_in(&a, false, INTERNAL).unwrap();
    assert_eq!(
        clean
            .retired
            .iter()
            .map(|r| r.slot_id.as_str())
            .collect::<Vec<_>>(),
        [slot_a.as_str()]
    );
    assert_eq!(ledger_ids(&store), Vec::<String>::new());
}

#[test]
fn a_slot_recorded_for_another_checkout_stays_even_with_our_origin() {
    let (root, store, key) = lease_fixture("slots-affinity");
    let a = checkout_dir(&root, "a");
    let b = checkout_dir(&root, "b");
    let slot_a = build_in(&store, &key, &a, false, Some(trusted_content_origin(&a)));

    let mut state = store.load().unwrap();
    for record in &mut state.records {
        record.checkout = Some(b.clone());
    }
    store.save(&state).unwrap();

    let clean = store.retire_in(&a, false, INTERNAL).unwrap();
    assert_eq!(retired_ids(&clean), Vec::<&str>::new());
    assert!(kept_reason(&clean, &slot_a).contains("another checkout"));
}

#[test]
fn a_running_clean_for_the_checkout_refuses_before_any_change() {
    let (root, store, key) = lease_fixture("slots-clean");
    let a = checkout_dir(&root, "a");
    let slot_a = build_in(&store, &key, &a, false, Some(trusted_content_origin(&a)));

    let mut state = store.load().unwrap();
    state.cleans.push(Clean {
        id: 7,
        checkout: a.clone(),
        process_group: None,
    });
    store.save(&state).unwrap();

    let error = store.retire_in(&a, false, INTERNAL).unwrap_err();
    assert!(error.contains("a clean is running"), "{error}");
    assert_eq!(ledger_ids(&store), [slot_a]);
}

const VOLUME_UUID: &str = "A6AC3ED7-33EA-46B4-8082-7254CF291ED2";

/// A Cargo workspace at `root/repo` whose member `apps/app` is named by a
/// nested manifest. Returns the workspace root.
fn nested_repo(root: &Path) -> PathBuf {
    let repo = checkout_dir(root, "repo");
    fs::write(
        repo.join("Cargo.toml"),
        "[workspace]\nmembers = [\"apps/app\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    let app = repo.join("apps/app");
    fs::create_dir_all(app.join("src")).unwrap();
    fs::write(
        app.join("Cargo.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(app.join("src/lib.rs"), "pub fn ok() {}\n").unwrap();
    repo
}

/// A removable pool under `internal`, created as a directory pool so slots
/// can be leased in it. Returns its root and a store over it.
fn removable_pool_under(internal: &Store, budget: u64) -> (PathBuf, Store) {
    let root = crate::removable::removable_control(internal.control())
        .parent()
        .unwrap()
        .to_path_buf();
    init_budget_pool(&root, budget).unwrap();
    let store = Store {
        control: root.join(MANAGED_NAME),
        payload: root.join("payload"),
        pool: root.clone(),
        backend: Backend::DirectoryBudget,
        budget: Some(budget),
        recorded_budget: budget,
        max_active: 16,
        sibling: None,
    };
    store.ensure_control().unwrap();
    (root, store)
}

/// Record the removable pool at `root` as an APFS volume mounted at `mount`,
/// the backend and Barge volume a registered removable pool keeps. The mount
/// never exists in these tests, so the volume is away.
fn record_as_volume(root: &Path, mount: &Path) {
    let path = root.join("config.json");
    let mut config: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    config["backend"] = "apfs-volume-v1".into();
    config["volume"] = json!({
        "mount_point": mount,
        "volume_uuid": VOLUME_UUID,
        "payload_dir": "builds/oxide/pool",
    });
    fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();

    // The directory pool named its Barge volume after its own root; the
    // registered volume is the one at `mount`.
    let volumes = root.join(MANAGED_NAME).join("barge").join("volumes.json");
    let mut state: serde_json::Value =
        serde_json::from_slice(&fs::read(&volumes).unwrap()).unwrap();
    state["volumes"] = json!([{
        "name": "pool",
        "uuid": VOLUME_UUID,
        "mount": mount,
        "root_dir": "",
        "availability": "permanent",
        "durability": "expendable",
        "reserve_bytes": 0,
        "floor_bytes": 0,
    }]);
    fs::write(&volumes, serde_json::to_vec(&state).unwrap()).unwrap();

    // Its slots folder is the registered one, as a registration declares it.
    let area = root
        .join(MANAGED_NAME)
        .join("barge")
        .join("areas")
        .join("oxide.pool.json");
    let mut declared: serde_json::Value =
        serde_json::from_slice(&fs::read(&area).unwrap()).unwrap();
    declared["folder"] = "builds/oxide/pool/slots".into();
    fs::write(&area, serde_json::to_vec(&declared).unwrap()).unwrap();

    // A registered pool keeps its payload on the volume, never at its control
    // root, and the recorded open refuses a payload entry there. Move the
    // directory pool's payload onto the away volume's stand-in: its contents
    // stay on disk, but the mount they are recorded under never exists.
    let stored = mount
        .parent()
        .unwrap()
        .join("away-volume-contents")
        .join("builds")
        .join("oxide")
        .join("pool");
    fs::create_dir_all(stored.parent().unwrap()).unwrap();
    fs::rename(root.join("payload"), &stored).unwrap();
}

/// Write the registration `register-removable` keeps in the internal control
/// directory, for a volume mounted at `mount`.
fn register_volume(internal: &Store, mount: &Path) {
    let registration = Registration {
        version: REGISTRATION_VERSION,
        mount_point: mount.to_path_buf(),
        volume_uuid: VOLUME_UUID.to_owned(),
        container_uuid: VOLUME_UUID.to_owned(),
        reserve_bytes: 1 << 20,
        cap_bytes: 1 << 30,
        quota_bytes: None,
        capacity_bytes: None,
        registered_ms: 1,
        mode: DriveMode::Permanent,
        payload_dir: "builds/oxide/pool".to_owned(),
        outputs_dir: "builds/oxide/outputs".to_owned(),
    };
    crate::removable::write_registration(internal.control(), &registration).unwrap();
}

/// The production seam, as `clean --slots` runs it: a registered removable pool
/// whose volume is away, a nested manifest naming the checkout, and an
/// unrelated slot in the internal pool.
#[test]
fn a_registered_removable_pool_that_is_away_is_reported_through_the_clean_path() {
    let (root, internal, key) = lease_fixture("slots-seam-away");
    let (removable_root, removable) = removable_pool_under(&internal, 1 << 30);
    let mount = root.join("missing-volume");

    let repo = nested_repo(&root);
    let a =
        identity::locate_workspace(crate::CARGO, Some(&repo.join("apps/app/Cargo.toml"))).unwrap();
    assert_eq!(a, repo, "a nested manifest must name the workspace root");
    let b = checkout_dir(&root, "b");

    let removable_slot = build_in(
        &removable,
        &key,
        &a,
        false,
        Some(trusted_content_origin(&a)),
    );
    let internal_slot_a = build_in(&internal, &key, &a, false, Some(trusted_content_origin(&a)));
    let slot_b = build_in(&internal, &key, &b, false, Some(trusted_content_origin(&b)));
    record_as_volume(&removable_root, &mount);
    register_volume(&internal, &mount);

    let plan = crate::removable::retire_sole_use_slots(&internal, &a, true).unwrap();
    assert_eq!(retired_ids(&plan), [internal_slot_a.as_str()], "{plan:?}");
    assert_eq!(plan.kept.len(), 1, "only the away slot is kept: {plan:?}");
    assert!(plan.kept[0].removable && plan.kept[0].slot_id == removable_slot);
    assert_eq!(ledger_ids(&internal).len(), 2, "a dry run removed a slot");

    let clean = crate::removable::retire_sole_use_slots(&internal, &a, false).unwrap();
    assert_eq!(retired_ids(&clean), [internal_slot_a.as_str()], "{clean:?}");
    assert!(clean.retired.iter().all(|slot| !slot.removable));
    assert_eq!(clean.kept.len(), 1, "{clean:?}");
    let kept = &clean.kept[0];
    assert!(
        kept.removable && kept.slot_id == removable_slot,
        "{clean:?}"
    );
    assert!(kept.reason.contains("away"), "{}", kept.reason);
    assert_eq!(
        ledger_ids(&internal),
        [slot_b],
        "B's slot was touched or reported"
    );
    // The away pool cannot be opened in full, so its membership is read from
    // the recorded snapshot, as the clean path itself reads it.
    assert_eq!(recorded_ids(&removable_root), [removable_slot]);
}

/// The slot ids a removable pool's recorded snapshot holds. An away pool
/// cannot be opened in full, so its ledger is read the way the clean path
/// reads it.
fn recorded_ids(pool: &Path) -> Vec<String> {
    let mut ids: Vec<String> = snapshot(pool)
        .unwrap()
        .slots
        .into_iter()
        .map(|slot| slot.slot_id)
        .collect();
    ids.sort();
    ids
}

/// The mount root of the volume that holds `path`: its ancestor directly under
/// `/Volumes`, or `None` when `path` sits on the system volume. A registered
/// removable volume must be mounted under `/Volumes`, so only scratch there can
/// host a present registered pool.
#[cfg(target_os = "macos")]
fn volume_mount_holding(path: &Path) -> Option<PathBuf> {
    path.ancestors()
        .find(|dir| dir.parent() == Some(Path::new("/Volumes")))
        .map(Path::to_path_buf)
}

/// Register the real volume mounted at `mount` as the removable pool, as
/// `register-removable` does after its host identity checks: the volume's
/// pool is created with its payload at `payload_dir` on that volume, then the
/// registration is written. The `diskutil` identity gate is the one step not
/// run here; `select` and the clean seam run unchanged.
#[cfg(target_os = "macos")]
fn register_present(internal: &Store, mount: &Path, payload_dir: &str) -> String {
    let binding = oxide_storage::volume::Binding::open(mount, None).unwrap();
    let uuid = binding.uuid().to_owned();
    let pool = crate::removable::removable_control(internal.control())
        .parent()
        .unwrap()
        .to_path_buf();
    oxide_storage::lease::managed::init_volume_pool(&pool, &binding, payload_dir, 1 << 30).unwrap();
    let registration = Registration {
        version: REGISTRATION_VERSION,
        mount_point: mount.to_path_buf(),
        volume_uuid: uuid.clone(),
        container_uuid: uuid.clone(),
        reserve_bytes: 1 << 20,
        cap_bytes: 1 << 30,
        quota_bytes: None,
        capacity_bytes: None,
        registered_ms: 1,
        mode: DriveMode::Permanent,
        payload_dir: payload_dir.to_owned(),
        outputs_dir: "builds/oxide/outputs".to_owned(),
    };
    crate::removable::write_registration(internal.control(), &registration).unwrap();
    uuid
}

/// `(slot id, removable)` for every retired slot, sorted, so a plan from two
/// pools compares as one list.
#[cfg(target_os = "macos")]
fn retired_by_pool(clean: &SlotClean) -> Vec<(String, bool)> {
    let mut retired: Vec<(String, bool)> = clean
        .retired
        .iter()
        .map(|slot| (slot.slot_id.clone(), slot.removable))
        .collect();
    retired.sort();
    retired
}

/// The present-volume test's skip decision, checked on paths alone: a path
/// under a volume mounted under `/Volumes` finds that mount, and a path on the
/// system volume finds none. Touches no filesystem.
#[cfg(target_os = "macos")]
#[test]
fn the_present_volume_mount_is_found_only_under_volumes() {
    assert_eq!(
        volume_mount_holding(Path::new("/Volumes/barge-ram/scratch/run/one")),
        Some(PathBuf::from("/Volumes/barge-ram"))
    );
    assert_eq!(
        volume_mount_holding(Path::new("/Volumes/barge-ram")),
        Some(PathBuf::from("/Volumes/barge-ram"))
    );
    assert_eq!(
        volume_mount_holding(Path::new("/private/var/folders/x/T/run")),
        None
    );
    assert_eq!(
        volume_mount_holding(Path::new("/Users/runner/work/oxide")),
        None
    );
}

/// The production seam with a registered removable pool on a present volume:
/// the same nested manifest, unrelated slot and dry-run-then-real run as the
/// away case, but the removable slot is retired from its own pool.
///
/// This needs the task scratch on a volume mounted under `/Volumes`, which the
/// local covering selector provides. Where the scratch sits on the system
/// volume (the hosted CI runner), no registered volume can exist there, so the
/// test says so and passes; the away case still runs everywhere.
#[cfg(target_os = "macos")]
#[test]
fn a_registered_removable_pool_on_a_present_volume_is_retired_through_the_clean_path() {
    let (root, internal, key) = lease_fixture("slots-seam-present");
    let Some(mount) = volume_mount_holding(&root) else {
        eprintln!(
            "skipped: {} is not on a volume mounted under /Volumes; the present-volume path runs where the task scratch is",
            root.display()
        );
        return;
    };
    let payload_dir = root.strip_prefix(&mount).unwrap().join("removable-payload");
    register_present(&internal, &mount, payload_dir.to_str().unwrap());

    let selected = crate::removable::select(internal.clone()).unwrap();
    assert!(
        selected.removable,
        "the present volume was not selected: {:?}",
        selected.note
    );
    let removable = selected.store;

    let repo = nested_repo(&root);
    let a =
        identity::locate_workspace(crate::CARGO, Some(&repo.join("apps/app/Cargo.toml"))).unwrap();
    assert_eq!(a, repo, "a nested manifest must name the workspace root");
    let b = checkout_dir(&root, "b");

    let removable_slot = build_in(
        &removable,
        &key,
        &a,
        false,
        Some(trusted_content_origin(&a)),
    );
    let internal_slot_a = build_in(&internal, &key, &a, false, Some(trusted_content_origin(&a)));
    let slot_b = build_in(&internal, &key, &b, false, Some(trusted_content_origin(&b)));

    let mut expected = vec![
        (internal_slot_a.clone(), false),
        (removable_slot.clone(), true),
    ];
    expected.sort();

    let plan = crate::removable::retire_sole_use_slots(&internal, &a, true).unwrap();
    assert_eq!(retired_by_pool(&plan), expected, "{plan:?}");
    assert!(
        plan.kept.is_empty(),
        "nothing is kept on a present volume: {plan:?}"
    );
    assert_eq!(ledger_ids(&internal).len(), 2, "a dry run removed a slot");
    assert_eq!(ledger_ids(&removable), [removable_slot.as_str()]);

    let clean = crate::removable::retire_sole_use_slots(&internal, &a, false).unwrap();
    assert_eq!(retired_by_pool(&clean), expected, "{clean:?}");
    assert!(clean.kept.is_empty(), "{clean:?}");
    assert_eq!(
        ledger_ids(&internal),
        [slot_b],
        "B's slot was touched or reported"
    );
    assert!(
        ledger_ids(&removable).is_empty(),
        "the removable slot survived"
    );
}

/// A clean running in the removable pool refuses the run before any slot in
/// either pool is retired.
#[test]
fn a_clean_running_in_the_removable_pool_refuses_before_any_eviction() {
    let (root, internal, key) = lease_fixture("slots-cross-refuse");
    let (_other_root, removable, _) = lease_fixture("slots-cross-refuse-removable");
    let a = checkout_dir(&root, "a");
    let slot_internal = build_in(&internal, &key, &a, false, Some(trusted_content_origin(&a)));
    let slot_removable = build_in(
        &removable,
        &key,
        &a,
        false,
        Some(trusted_content_origin(&a)),
    );

    let mut state = removable.load().unwrap();
    state.cleans.push(Clean {
        id: 9,
        checkout: a.clone(),
        process_group: None,
    });
    removable.save(&state).unwrap();

    let pools = [
        (&internal, INTERNAL),
        (
            &removable,
            Reach {
                removable: true,
                away: None,
            },
        ),
    ];
    let error = retire_across(&pools, &a, false).unwrap_err();
    assert!(error.contains("a clean is running"), "{error}");
    assert_eq!(ledger_ids(&internal), [slot_internal]);
    assert_eq!(ledger_ids(&removable), [slot_removable]);
}

/// A clean that asks for the barrier between the internal pass and the
/// removable pass must wait for the whole run. Pausing after the internal pass
/// and attempting a clean from another thread shows the clean blocked until
/// the removable pass has finished.
#[test]
fn a_clean_that_asks_between_the_passes_waits_for_the_whole_run() {
    let (root, internal, key) = lease_fixture("slots-interleave");
    let (_other_root, removable, _) = lease_fixture("slots-interleave-removable");
    let a = checkout_dir(&root, "a");
    let slot_internal = build_in(&internal, &key, &a, false, Some(trusted_content_origin(&a)));
    let slot_removable = build_in(
        &removable,
        &key,
        &a,
        false,
        Some(trusted_content_origin(&a)),
    );

    let (paused_tx, paused_rx) = mpsc::channel();
    let (resume_tx, resume_rx) = mpsc::channel::<()>();
    set_pass_pause(
        &a,
        Box::new(move || {
            paused_tx.send(()).unwrap();
            resume_rx.recv().unwrap();
        }),
    );
    let run = {
        let (internal, removable, a) = (internal.clone(), removable.clone(), a.clone());
        thread::spawn(move || {
            retire_across(
                &[
                    (&internal, INTERNAL),
                    (
                        &removable,
                        Reach {
                            removable: true,
                            away: None,
                        },
                    ),
                ],
                &a,
                false,
            )
        })
    };
    paused_rx.recv().unwrap();

    let (asked_tx, asked_rx) = mpsc::channel();
    let asker = {
        let (internal, a) = (internal.clone(), a.clone());
        thread::spawn(move || {
            let outcome = internal.begin_clean(&a, &mut WaitAccounting::default());
            asked_tx.send(outcome).unwrap();
        })
    };
    assert!(
        asked_rx.recv_timeout(Duration::from_millis(300)).is_err(),
        "a clean began while the run held both pools"
    );

    resume_tx.send(()).unwrap();
    let clean = run.join().unwrap().unwrap();
    assert_eq!(retired_ids(&clean).len(), 2, "{clean:?}");
    asker.join().unwrap();
    match asked_rx.recv().unwrap().unwrap() {
        Cleaning::Guard(guard) => internal.abandon_clean(guard).unwrap(),
        Cleaning::Interrupted(_) => panic!("the clean was interrupted"),
    }
    assert_eq!(
        ledger_ids(&internal),
        Vec::<String>::new(),
        "{slot_internal}"
    );
    assert_eq!(
        ledger_ids(&removable),
        Vec::<String>::new(),
        "{slot_removable}"
    );
}

#[test]
fn slots_no_record_ties_to_this_checkout_are_not_reported() {
    let (root, store, key) = lease_fixture("slots-unrelated");
    let a = checkout_dir(&root, "a");
    let b = checkout_dir(&root, "b");
    let slot_b = build_in(&store, &key, &b, false, Some(trusted_content_origin(&b)));

    let plan = store.retire_in(&a, true, INTERNAL).unwrap();
    assert!(plan.retired.is_empty() && plan.kept.is_empty(), "{plan:?}");

    // An orphaned slot: no record names any checkout for it.
    let mut state = store.load().unwrap();
    state.records.clear();
    store.save(&state).unwrap();
    let plan = store.retire_in(&a, false, INTERNAL).unwrap();
    assert!(plan.retired.is_empty() && plan.kept.is_empty(), "{plan:?}");
    assert_eq!(ledger_ids(&store), [slot_b]);
}

#[test]
fn a_nested_manifest_names_the_checkout_root_a_build_recorded() {
    let (root, store, key) = lease_fixture("slots-nested");
    let repo = checkout_dir(&root, "repo");
    fs::write(
        repo.join("Cargo.toml"),
        "[workspace]\nmembers = [\"apps/app\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    let app = repo.join("apps/app");
    fs::create_dir_all(app.join("src")).unwrap();
    fs::write(
        app.join("Cargo.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(app.join("src/lib.rs"), "pub fn ok() {}\n").unwrap();

    // A build from the root and a clean through the nested manifest must name
    // one checkout: the Cargo workspace root, not the nested directory.
    let built = identity::locate_workspace(crate::CARGO, Some(&repo.join("Cargo.toml"))).unwrap();
    let cleaned = identity::locate_workspace(crate::CARGO, Some(&app.join("Cargo.toml"))).unwrap();
    assert_eq!(cleaned, built);
    assert_eq!(cleaned, repo);

    let slot = build_in(
        &store,
        &key,
        &built,
        false,
        Some(trusted_content_origin(&built)),
    );
    let clean = store.retire_in(&cleaned, false, INTERNAL).unwrap();
    assert_eq!(retired_ids(&clean), [slot.as_str()], "{clean:?}");
    assert_eq!(ledger_ids(&store), Vec::<String>::new());
}

#[test]
fn a_removable_slot_is_retired_from_its_own_pool_and_named_as_removable() {
    let (root, internal, key) = lease_fixture("slots-internal");
    let (_removable_root, removable, _) = lease_fixture("slots-removable");
    let a = checkout_dir(&root, "a");
    let b = checkout_dir(&root, "b");
    // A's slot on the removable pool, and A's and B's on the internal pool.
    // Each pool numbers its own slots, so the removable one may share a number.
    let removable_slot = build_in(
        &removable,
        &key,
        &a,
        false,
        Some(trusted_content_origin(&a)),
    );
    let internal_slot_a = build_in(&internal, &key, &a, false, Some(trusted_content_origin(&a)));
    let slot_b = build_in(&internal, &key, &b, false, Some(trusted_content_origin(&b)));

    let mut clean = SlotClean::default();
    for (pool, reach) in [
        (&internal, INTERNAL),
        (
            &removable,
            Reach {
                removable: true,
                away: None,
            },
        ),
    ] {
        clean.merge(pool.retire_in(&a, false, reach).unwrap());
    }

    assert!(
        clean
            .retired
            .iter()
            .any(|slot| slot.slot_id == removable_slot && slot.removable),
        "{clean:?}"
    );
    assert!(
        clean
            .retired
            .iter()
            .any(|slot| slot.slot_id == internal_slot_a && !slot.removable),
        "{clean:?}"
    );
    assert_eq!(clean.retired.len(), 2, "{clean:?}");
    assert!(clean.kept.is_empty(), "B's slot was reported: {clean:?}");
    assert_eq!(ledger_ids(&internal), [slot_b]);
    assert_eq!(ledger_ids(&removable), Vec::<String>::new());
}

#[test]
fn a_removable_pool_whose_volume_is_away_keeps_its_slots_with_the_reason() {
    let (root, removable, key) = lease_fixture("slots-away");
    let a = checkout_dir(&root, "a");
    let slot_a = build_in(
        &removable,
        &key,
        &a,
        false,
        Some(trusted_content_origin(&a)),
    );
    let away = "removable volume /Volumes/Example is away; its slots are kept until it returns";

    let clean = removable
        .retire_in(
            &a,
            false,
            Reach {
                removable: true,
                away: Some(away),
            },
        )
        .unwrap();
    assert!(clean.retired.is_empty(), "{clean:?}");
    let kept = clean
        .kept
        .iter()
        .find(|kept| kept.slot_id == slot_a)
        .unwrap_or_else(|| panic!("slot {slot_a} was not kept: {clean:?}"));
    assert_eq!(kept.reason, away);
    assert!(kept.removable);
    assert_eq!(ledger_ids(&removable), [slot_a]);
}

/// `oxide clean --slots` across internal and removable pools does not hold
/// internal admission while waiting for a busy removable gate (oxide#528).
#[test]
fn retire_across_does_not_hold_internal_while_waiting_for_removable() {
    let (root, internal, key) = lease_fixture("slots-paired-contention-internal");
    let (_other_root, removable, _) = lease_fixture("slots-paired-contention-removable");
    let a = checkout_dir(&root, "a");
    let _ = build_in(&internal, &key, &a, false, Some(trusted_content_origin(&a)));
    let _ = build_in(
        &removable,
        &key,
        &a,
        false,
        Some(trusted_content_origin(&a)),
    );

    let holder = super::control_io::open_admission_file(&removable.control)
        .unwrap()
        .unwrap();
    assert!(super::control_io::flock_nonblocking(&holder).unwrap());

    std::thread::scope(|scope| {
        let waiter = scope.spawn(|| {
            oxide_storage::timing::start_lock_trace(None);
            let clean = retire_across(
                &[
                    (&internal, INTERNAL),
                    (
                        &removable,
                        Reach {
                            removable: true,
                            away: None,
                        },
                    ),
                ],
                &a,
                true,
            )
            .unwrap();
            let line = oxide_storage::timing::take_line().unwrap();
            (clean, line)
        });
        std::thread::sleep(Duration::from_millis(400));
        let available = (0..20).any(|_| {
            let probe = super::control_io::open_admission_file(&internal.control)
                .unwrap()
                .unwrap();
            let available = super::control_io::flock_nonblocking(&probe).unwrap();
            if !available {
                std::thread::sleep(Duration::from_millis(5));
            }
            available
        });
        drop(holder);
        let (clean, line) = waiter.join().unwrap();
        assert_eq!(retired_ids(&clean).len(), 2, "{clean:?}");
        let report: serde_json::Value =
            serde_json::from_str(line.strip_prefix("oxide: timing ").unwrap()).unwrap();
        assert!(
            report["lock_waits"]["admission_lock"]["longest_ms"]
                .as_f64()
                .unwrap()
                >= 200.0,
            "{line}"
        );
        assert!(
            available,
            "internal admission remained held while removable admission was busy: {line}"
        );
    });
}
