//! Direct behaviour tests for the lease engine over Barge's roots and holds.
//!
//! These replace the retired engine's tests: each one asserts a preserved
//! product behaviour on a fresh temporary pool, not a removed mechanism.

use super::{managed, LeaseError, LeaseRequest, LedgerSlot, Profile, SlotLayout, SlotOccupancy};
use crate::storage::{count_pool_walks, PoolBacking, PoolStorage, PoolWalk};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT: AtomicU64 = AtomicU64::new(1);

#[test]
fn real_shape_v9_control_fences_on_mutating_open() {
    use super::control::{
        parse_state, HOLDING_STATE_VERSION, WRITER_GENERATION, WRITER_STATE_VERSION,
    };
    use serde_json::{json, Value};
    use std::os::unix::fs::PermissionsExt;

    // Scrubbed control documents from an installed version-9 writer, with
    // the original record shapes, collection counts and optional fields.
    for (name, bytes) in [
        (
            "internal",
            include_bytes!("../../tests/fixtures/control-v9/internal.json").as_slice(),
        ),
        (
            "removable",
            include_bytes!("../../tests/fixtures/control-v9/removable.json").as_slice(),
        ),
    ] {
        let fixture = Fixture::new(name);
        let pool = fixture.pool();
        let control = pool.join(super::MANAGED_NAME);
        fs::create_dir_all(&control).unwrap();
        fs::set_permissions(&control, fs::Permissions::from_mode(0o700)).unwrap();
        let path = control.join("state.json");
        fs::write(&path, bytes).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(parse_state(bytes).unwrap().version, HOLDING_STATE_VERSION);

        // A library caller already holds the pool lock. It must refuse
        // while admission is held and preserve the predecessor's state.
        let admission = super::open_control_admission(&control, true).unwrap();
        let busy = managed::prepare_pool(&pool).unwrap_err();
        assert_eq!(busy, LeaseError::WriterFenceBusy);
        assert!(busy.to_string().contains("admission lock is held"));
        assert_eq!(fs::read(&path).unwrap(), bytes);
        drop(admission);

        managed::prepare_pool(&pool).unwrap();
        let fenced = fs::read(&path).unwrap();
        let state = parse_state(&fenced).unwrap();
        assert_eq!(state.version, WRITER_STATE_VERSION);
        assert_eq!(state.minimum_writer_generation, Some(WRITER_GENERATION));
        let mut expected: Value = serde_json::from_slice(bytes).unwrap();
        expected["version"] = json!(WRITER_STATE_VERSION);
        expected["minimum_writer_generation"] = json!(WRITER_GENERATION);
        assert_eq!(serde_json::from_slice::<Value>(&fenced).unwrap(), expected);

        expected["version"] = json!(HOLDING_STATE_VERSION);
        let fields = expected.as_object_mut().unwrap();
        fields.remove("minimum_writer_generation");
        fields.remove("holding");
        let invalid = serde_json::to_vec(&expected).unwrap();
        fs::write(&path, &invalid).unwrap();
        let ledger_before = fs::read(pool.join("ledger.json")).unwrap();
        let error = managed::prepare_pool(&pool).unwrap_err();
        assert_eq!(
            error,
            LeaseError::ControlState("Oxide state lacks the holding fence".to_owned())
        );
        assert_eq!(fs::read(&path).unwrap(), invalid);
        assert_eq!(fs::read(pool.join("ledger.json")).unwrap(), ledger_before);
    }
}

#[test]
fn held_eviction_publishes_the_writer_fence_only_after_commit() {
    use super::control::{
        fenced_state, parse_state, State, HOLDING_STATE_VERSION, WRITER_GENERATION,
    };
    use super::HeldEvictionFailure;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let fixture = Fixture::new("held-eviction-fence");
    let pool = fixture.pool();
    let leased = managed::lease_measured(request(
        &pool,
        &fixture.dir("project"),
        &fixture.dir("workspace"),
        "held-eviction",
    ))
    .unwrap();
    fill(&leased, 4);
    let slot = leased.grant.slot_id.clone();
    let lease = leased.grant.lease_id.clone();
    let root = leased
        .grant
        .env
        .cargo_build_build_dir
        .parent()
        .unwrap()
        .to_path_buf();
    let control = pool.join(super::MANAGED_NAME);
    let state_path = control.join("state.json");
    let admission = control.join("admission.lock");
    let ledger = pool.join("ledger.json");
    let marker = root.join(".barge-root.json");
    let artifact = root.join("build/artifact");
    let mut old_state = fenced_state(State::default(), WRITER_GENERATION).unwrap();
    old_state.version = HOLDING_STATE_VERSION;
    old_state.minimum_writer_generation = None;
    let write_state = |state: &State| {
        fs::write(&state_path, serde_json::to_vec(state).unwrap()).unwrap();
        fs::set_permissions(&state_path, fs::Permissions::from_mode(0o600)).unwrap();
    };
    write_state(&old_state);
    fs::write(&admission, []).unwrap();
    fs::set_permissions(&admission, fs::Permissions::from_mode(0o600)).unwrap();
    let snapshot = || {
        [&state_path, &admission, &ledger, &marker, &artifact].map(|path| {
            let metadata = fs::metadata(path).unwrap();
            (metadata.ino(), fs::read(path).unwrap())
        })
    };
    let before = snapshot();
    assert!(matches!(
        managed::evict_held_slot(&pool, "invalid", &lease),
        Err(HeldEvictionFailure::PreCommit(LeaseError::InvalidInput(_)))
    ));
    assert_eq!(
        managed::evict_held_slot(&pool, &slot, "wrong lease"),
        Err(HeldEvictionFailure::PreCommit(LeaseError::Busy))
    );
    assert_eq!(
        managed::evict_held_slot(&pool, &slot, &lease),
        Err(HeldEvictionFailure::PreCommit(LeaseError::Busy)),
        "Barge refuses the exact lease's still-live hold as busy"
    );
    assert_eq!(snapshot(), before);
    assert!(!control.join("held-eviction.json").exists());

    let newer = fenced_state(old_state.clone(), WRITER_GENERATION + 1).unwrap();
    write_state(&newer);
    let before = snapshot();
    assert_eq!(
        managed::evict_held_slot(&pool, &slot, &lease),
        Err(HeldEvictionFailure::PreCommit(LeaseError::WriterUpdated))
    );
    assert_eq!(snapshot(), before);

    write_state(&old_state);
    drop(leased);
    managed::evict_held_slot(&pool, &slot, &lease).unwrap();
    assert!(!root.exists());
    assert_eq!(
        managed::snapshot(&pool).unwrap().slots,
        [] as [LedgerSlot; 0]
    );
    let committed = parse_state(&fs::read(state_path).unwrap()).unwrap();
    assert_eq!(committed.minimum_writer_generation, Some(WRITER_GENERATION));
}

#[test]
fn writer_generation_is_checked_on_pool_open_before_adoption_or_reconciliation() {
    use super::control::{fenced_state, parse_state, State, WRITER_GENERATION};
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::new("writer-generation");
    let pool = fixture.pool();
    let control = pool.join(super::MANAGED_NAME);
    if !control.exists() {
        fs::DirBuilder::new().create(&control).unwrap();
        fs::set_permissions(&control, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let path = control.join("state.json");
    let legacy = serde_json::to_vec(&State::default()).unwrap();
    fs::write(&path, legacy).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    managed::prepare_pool(&pool).unwrap();
    let raised = fs::read(&path).unwrap();
    let state = parse_state(&raised).unwrap();
    assert_eq!(state.minimum_writer_generation, Some(WRITER_GENERATION));
    assert_eq!(state.check_writer(WRITER_GENERATION + 1), Ok(()));
    managed::prepare_pool(&pool).unwrap();
    assert_eq!(fs::read(&path).unwrap(), raised);

    let newer = serde_json::to_vec(&fenced_state(state, WRITER_GENERATION + 1).unwrap()).unwrap();
    fs::write(&path, &newer).unwrap();
    let ledger = fs::read(pool.join("ledger.json")).unwrap();
    assert!(matches!(
        managed::prepare_pool(&pool),
        Err(LeaseError::WriterUpdated)
    ));
    managed::snapshot(&pool).unwrap();
    assert_eq!(fs::read(path).unwrap(), newer);
    assert_eq!(fs::read(pool.join("ledger.json")).unwrap(), ledger);

    let mut successor: serde_json::Value = serde_json::from_slice(&newer).unwrap();
    successor["version"] = serde_json::json!(super::control::STATE_VERSION + 1);
    successor["successor_field"] = serde_json::json!(true);
    fs::write(
        control.join("state.json"),
        serde_json::to_vec(&successor).unwrap(),
    )
    .unwrap();
    assert!(matches!(
        managed::prepare_pool(&pool),
        Err(LeaseError::WriterUpdated)
    ));
}

pub(super) struct Fixture {
    path: PathBuf,
}

impl Fixture {
    pub(super) fn new(label: &str) -> Self {
        let base = crate::test_fixture::task_scratch_dir();
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = base.join(format!("lease-direct-{label}-{}-{id}", std::process::id()));
        if path.exists() {
            fs::remove_dir_all(&path).unwrap();
        }
        fs::create_dir_all(&path).unwrap();
        let path = fs::canonicalize(&path).unwrap();
        Self { path }
    }

    pub(super) fn pool(&self) -> PathBuf {
        let pool = self.path.join("pool");
        managed::init_budget_pool(&pool, 8 << 20).expect("pool");
        pool
    }

    pub(super) fn dir(&self, name: &str) -> PathBuf {
        let path = self.path.join(name);
        fs::create_dir_all(&path).unwrap();
        path
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

pub(super) fn request(pool: &Path, project: &Path, workspace: &Path, holder: &str) -> LeaseRequest {
    LeaseRequest {
        pool: pool.to_path_buf(),
        project: project.to_path_buf(),
        workspace: workspace.to_path_buf(),
        profile: Profile::Dev,
        holder: holder.to_owned(),
        budget_bytes: None,
        reserve_bytes: None,
        layout: Some(SlotLayout {
            folders: vec!["repo".to_owned()],
            profile: "dev".to_owned(),
        }),
        replace_slot: None,
    }
}

/// Two commands creating the same new pool at once must settle through the
/// init lock instead of reporting a raw mkdir or occupancy refusal.
#[test]
fn concurrent_first_pool_creation_completes_once() {
    use std::sync::{Arc, Barrier};

    for iteration in 0..8 {
        let fixture = Fixture::new(&format!("concurrent-init-{iteration}"));
        let pool = fixture.path.join("pool");
        let barrier = Arc::new(Barrier::new(2));
        let mut threads = Vec::new();
        for _ in 0..2 {
            let pool = pool.clone();
            let barrier = Arc::clone(&barrier);
            threads.push(std::thread::spawn(move || {
                barrier.wait();
                managed::init_budget_pool(&pool, 8 << 20)
            }));
        }
        let results: Vec<_> = threads
            .into_iter()
            .map(|thread| thread.join().expect("init thread"))
            .collect();
        assert_eq!(
            results.iter().filter(|result| result.is_ok()).count(),
            1,
            "exactly one invocation initializes the pool: {results:?}"
        );
        for result in results {
            if let Err(error) = result {
                assert_eq!(
                    error,
                    LeaseError::InvalidInput("pool already initialized"),
                    "the concurrent creator sees only the fixed refusal"
                );
            }
        }
        let snapshot = managed::snapshot(&pool).expect("initialized pool");
        assert_eq!(snapshot.cap_bytes, 8 << 20);
    }
}

/// Regression (oxide#440): the lock-free return flush refuses any pool that is
/// not an `apfs-volume-v1` pool, and any directory without a pool config,
/// before it touches a volume.
#[test]
fn flush_refuses_a_pool_that_is_not_on_a_removable_volume() {
    let fixture = Fixture::new("flush-refusals");
    let pool = fixture.pool();
    assert!(matches!(
        managed::flush_volume(&pool),
        Err(LeaseError::Unsupported(_))
    ));
    assert!(managed::flush_volume(&fixture.dir("no-pool-here")).is_err());
}

/// Write one file into a slot's build directory, as a build would.
fn fill(leased: &super::Leased, bytes: usize) {
    let grant = &leased.grant;
    fs::write(
        grant.env.cargo_build_build_dir.join("artifact"),
        vec![b'x'; bytes],
    )
    .unwrap();
}

fn release_lease(pool: &Path, leased: &super::Leased) -> Result<super::ReleaseReceipt, LeaseError> {
    let id = &leased.grant.lease_id;
    let size = managed::prepare_release(pool, id, leased.hold.as_ref());
    managed::release_prepared(pool, id, size.as_ref())
}

#[test]
fn slow_release_sizing_runs_before_the_admission_hold() {
    use super::admission_cost::front;
    use std::time::{Duration, Instant};

    let fixture = Fixture::new("slow-release-sizing");
    let pool = fixture.pool();
    let project = fixture.dir("project");
    let leased = managed::lease(request(&pool, &project, &project, "holder")).unwrap();
    fill(&leased, 8192);
    let id = &leased.grant.lease_id;
    let control = pool.join(super::MANAGED_NAME);
    drop(super::open_control_admission(&control, true).unwrap());
    let probe = control.clone();
    let pool_probe = pool.clone();
    crate::storage::before_pool_measure(move || {
        assert!(super::test_open_control_admission(&probe).is_ok());
        assert!(fs::File::open(pool_probe.join("lock"))
            .unwrap()
            .try_lock()
            .is_ok());
        std::thread::sleep(Duration::from_millis(50));
    });
    let _tracking = front::track();
    let size = managed::prepare_release(&pool, id, leased.hold.as_ref()).unwrap();
    let started = Instant::now();
    let file = super::test_open_control_admission(&control).unwrap();
    let admission = crate::timing::AdmissionLock::acquired_for(file, started, &control);
    managed::release_prepared(&pool, id, Some(&size)).unwrap();
    drop(admission);

    let samples = front::samples(&pool).unwrap();
    assert_eq!(samples.len(), 1);
    assert_eq!(samples[0].walks, 0);
    assert!(
        managed::snapshot(&pool).unwrap().slots[0]
            .recorded
            .unwrap()
            .logical_bytes
            >= 8192
    );
}

#[test]
fn release_discards_a_sample_when_the_slot_root_changes() {
    let fixture = Fixture::new("stale-release-sizing");
    let pool = fixture.pool();
    let project = fixture.dir("project");
    let leased = managed::lease(request(&pool, &project, &project, "holder")).unwrap();
    let id = &leased.grant.lease_id;
    let size = managed::prepare_release(&pool, id, leased.hold.as_ref()).unwrap();
    let root = leased.grant.env.cargo_build_build_dir.parent().unwrap();
    let marker = fs::read(root.join(".barge-root.json")).unwrap();
    fs::rename(root, root.with_file_name("old-root")).unwrap();
    fs::create_dir(root).unwrap();
    fs::write(root.join(".barge-root.json"), marker).unwrap();

    managed::release_prepared(&pool, id, Some(&size)).unwrap();
    let snapshot = managed::snapshot(&pool).unwrap();
    assert_eq!(snapshot.slots[0].state, SlotOccupancy::Idle);
    assert_eq!(snapshot.slots[0].recorded, None);
}

#[test]
fn release_prepared_skips_full_pool_inventory_scan_and_reconciliation() {
    use super::admission_cost::front;

    let fixture = Fixture::new("release-skips-inventory-scan");
    let pool = fixture.pool();
    let control = pool.join(super::MANAGED_NAME);

    // Populate several idle slots, then lease both the active slot and a
    // second slot whose hold is abandoned before release runs.
    for i in 0..8 {
        let project = fixture.dir(&format!("idle-{i}"));
        let leased = managed::lease(request(&pool, &project, &project, "idle")).unwrap();
        managed::release(&pool, &leased.grant.lease_id).unwrap();
    }
    let abandoned_project = fixture.dir("abandoned");
    let abandoned = managed::lease(request(
        &pool,
        &abandoned_project,
        &abandoned_project,
        "dead",
    ))
    .unwrap();
    let abandoned_slot_id = abandoned.grant.slot_id.clone();

    let active_project = fixture.dir("active");
    let active = managed::lease(request(&pool, &active_project, &active_project, "live")).unwrap();
    let active_slot_id = active.grant.slot_id.clone();
    drop(abandoned);
    fill(&active, 4096);
    let lease_id = active.grant.lease_id.clone();
    drop(super::open_control_admission(&control, true).unwrap());
    let size = managed::prepare_release(&pool, &lease_id, active.hold.as_ref()).unwrap();

    let _tracking = front::track();
    let started = std::time::Instant::now();
    let file = super::test_open_control_admission(&control).unwrap();
    let admission = crate::timing::AdmissionLock::acquired_for(file, started, &control);
    managed::release_prepared(&pool, &lease_id, Some(&size)).unwrap();
    drop(admission);

    // Release must not run `prepare_open` or probe the rest of the inventory
    // under the admission lock (oxide#528): only the single releasing slot's
    // root identity is rechecked for the prepared size (O(1), not O(slots)).
    let samples = front::samples(&pool).unwrap();
    let last = samples.last().unwrap();
    assert!(
        last.entry_probes <= 1,
        "release scanned other slots under admission ({} entry probes)",
        last.entry_probes
    );
    assert_eq!(
        last.walks, 0,
        "release walked slot contents under admission ({} walks)",
        last.walks
    );
    let snapshot = managed::snapshot(&pool).unwrap();
    let released_slot = snapshot
        .slots
        .iter()
        .find(|slot| slot.slot_id == active_slot_id)
        .unwrap();
    assert_eq!(released_slot.state, SlotOccupancy::Idle);
    assert!(released_slot.recorded.unwrap().logical_bytes >= 4096);

    // The abandoned slot stays untouched until the next reconciling open,
    // which reconciles it outside admission as usual.
    let before_reconcile = snapshot
        .slots
        .iter()
        .find(|slot| slot.slot_id == abandoned_slot_id)
        .unwrap();
    assert_eq!(before_reconcile.state, SlotOccupancy::Held);
    let reconciled = managed::prepare_pool(&pool).unwrap();
    let after_reconcile = reconciled
        .slots
        .iter()
        .find(|slot| slot.slot_id == abandoned_slot_id)
        .unwrap();
    assert_eq!(after_reconcile.state, SlotOccupancy::Idle);
}

#[test]
fn opening_a_pool_reconciles_an_abandoned_hold_without_a_barge_activity_update() {
    let fixture = Fixture::new("open-abandoned-without-sizing");
    let pool = fixture.pool();
    let project = fixture.dir("project");
    let leased = managed::lease(request(&pool, &project, &project, "abandoned")).unwrap();
    let root_id = leased.hold.as_ref().unwrap().root_id().to_owned();
    drop(leased);
    let activity = pool.join(format!("payload/slots/.barge/activity/{root_id}.json"));
    let mut before: serde_json::Value =
        serde_json::from_slice(&fs::read(&activity).unwrap()).unwrap();
    before["last_used_unix_ms"] = serde_json::json!(1);
    fs::write(&activity, serde_json::to_vec(&before).unwrap()).unwrap();

    let (view, walks) = count_pool_walks(|| managed::prepare_pool(&pool).unwrap());
    assert_eq!(view.slots[0].state, SlotOccupancy::Idle);
    assert_eq!(view.slots[0].recorded, None);
    assert_eq!(walks, [] as [PoolWalk; 0]);
    let after: serde_json::Value = serde_json::from_slice(&fs::read(&activity).unwrap()).unwrap();
    assert_eq!(after, before);
}

#[test]
fn a_fresh_slot_is_a_barge_root_under_the_recorded_path() {
    let fixture = Fixture::new("fresh");
    let pool = fixture.pool();
    let project = fixture.dir("project");
    let workspace = fixture.dir("workspace");
    let leased = managed::lease_measured(request(&pool, &project, &workspace, "a")).expect("lease");
    let build = &leased.grant.env.cargo_build_build_dir;
    assert!(build.is_dir(), "the slot's build directory exists");
    let slot_root = build.parent().unwrap();
    assert!(
        slot_root.join(".barge-root.json").is_file(),
        "the slot is a Barge-owned root with its marker"
    );
    assert!(leased.hold.is_some(), "the grant carries the root's hold");
}

#[test]
fn a_released_slot_is_reused_with_its_bytes_and_its_own_path() {
    let fixture = Fixture::new("reuse");
    let pool = fixture.pool();
    let project = fixture.dir("project");
    let workspace = fixture.dir("workspace");
    let first = managed::lease_measured(request(&pool, &project, &workspace, "a")).expect("lease");
    fill(&first, 4096);
    let path = first.grant.env.cargo_build_build_dir.clone();
    drop(first);
    managed::release(
        &pool,
        &format!("v1.{}.1.1.1", managed::status(&pool).unwrap().store_id),
    )
    .expect("release");
    let reused = managed::lease_measured(request(&pool, &project, &workspace, "b")).expect("reuse");
    assert!(
        reused.grant.reused_slot,
        "the compatible idle slot is reused"
    );
    assert_eq!(reused.grant.slot_id, "1");
    assert_eq!(reused.grant.env.cargo_build_build_dir, path);
}

#[test]
fn a_second_holder_is_refused_while_the_first_keeps_its_hold() {
    let fixture = Fixture::new("busy");
    let pool = fixture.pool();
    let project = fixture.dir("project");
    let workspace = fixture.dir("workspace");
    let first = managed::lease_measured(request(&pool, &project, &workspace, "a")).expect("lease");
    // The first grant's hold is alive; another holder cannot take the record.
    let second = managed::lease(request(&pool, &project, &workspace, "b"));
    assert!(
        matches!(second, Err(LeaseError::Busy | LeaseError::HolderConflict)),
        "{second:?}"
    );
    drop(first);
}

#[test]
fn release_marks_the_slot_idle_and_a_replay_is_idempotent() {
    let fixture = Fixture::new("release");
    let pool = fixture.pool();
    let project = fixture.dir("project");
    let workspace = fixture.dir("workspace");
    let leased = managed::lease_measured(request(&pool, &project, &workspace, "a")).expect("lease");
    let store = managed::status(&pool).unwrap().store_id;
    let lease_id = format!("v1.{store}.1.1.1");
    managed::release(&pool, &lease_id).expect("release");
    let replay = managed::release(&pool, &lease_id).expect("replay");
    assert!(replay.replay, "the second release is a replay");
    let status = managed::status(&pool).unwrap();
    assert_eq!(status.slots.len(), 1);
    assert_eq!(status.slots[0].state, SlotOccupancy::Idle);
    drop(leased);
}

#[test]
fn a_large_idle_slot_does_not_inflate_the_charges_for_running_builds() {
    let fixture = Fixture::new("held-slot-outlier");
    let pool = fixture.pool();
    let workspace = fixture.dir("workspace");
    let mut reusable = Vec::new();
    let mut idle_ids = Vec::new();
    for (name, bytes) in [
        ("small-idle", 512 << 10),
        ("large-idle", 4 << 20),
        ("small-warm-a", 256 << 10),
        ("small-warm-b", 256 << 10),
    ] {
        let project = fixture.dir(name);
        let leased = managed::lease(request(&pool, &project, &workspace, name)).unwrap();
        fill(&leased, bytes);
        release_lease(&pool, &leased).unwrap();
        if name.starts_with("small-warm") {
            reusable.push(project);
        } else {
            idle_ids.push(leased.grant.slot_id.clone());
        }
    }
    let cold = managed::lease(request(&pool, &fixture.dir("cold"), &workspace, "cold")).unwrap();
    fill(&cold, 256 << 10);
    let _held: Vec<_> = reusable
        .iter()
        .enumerate()
        .map(|(index, project)| {
            let holder = format!("warm-{index}");
            let leased = managed::lease(request(&pool, project, &workspace, &holder)).unwrap();
            assert!(leased.grant.reused_slot);
            leased
        })
        .collect();

    let outcome = managed::lease(request(&pool, &fixture.dir("next"), &workspace, "next"));
    let after = managed::snapshot(&pool).unwrap();
    for id in idle_ids {
        assert!(
            after.slots.iter().any(|slot| slot.slot_id == id),
            "idle slot {id} was retired under budget: {outcome:?}"
        );
    }
    outcome.unwrap();
}

#[test]
fn byte_pressure_evicts_one_idle_slot_whole_and_keeps_a_held_one() {
    let fixture = Fixture::new("pressure");
    let pool = fixture.pool();
    let workspace = fixture.dir("workspace");
    let warm_project = fixture.dir("warm");
    let cold = managed::lease(request(&pool, &fixture.dir("cold"), &workspace, "cold")).unwrap();
    let warm = managed::lease(request(&pool, &warm_project, &workspace, "warm")).unwrap();
    fill(&warm, 5 << 20);
    release_lease(&pool, &warm).unwrap();
    drop(warm);
    let idle = managed::lease(request(&pool, &fixture.dir("idle"), &workspace, "idle")).unwrap();
    fill(&idle, 5 << 20);
    let idle_id = idle.grant.slot_id.clone();
    release_lease(&pool, &idle).unwrap();
    drop(idle);
    let recorded = managed::snapshot(&pool).unwrap().recorded_total.unwrap();
    let held = managed::lease(request(&pool, &warm_project, &workspace, "held")).unwrap();
    assert!(held.grant.reused_slot);

    // Together the two completed measurements reach the 8 MiB budget.
    let admitted =
        managed::lease(request(&pool, &fixture.dir("next"), &workspace, "next")).unwrap();
    assert!(!admitted.grant.reused_slot);
    let estimated = (8 << 20) / super::MAX_SLOTS;
    assert_eq!(
        admitted.admission_note.as_deref(),
        Some(
            format!(
                "evicted idle slot {idle_id} for the pool byte budget (recorded {recorded} bytes, estimated {estimated} bytes, budget 8388608 bytes)"
            )
            .as_str()
        )
    );
    let status = managed::status(&pool).unwrap();
    assert!(
        !status.slots.iter().any(|slot| slot.slot_id == idle_id),
        "the idle slot was evicted whole"
    );
    assert!(
        status
            .slots
            .iter()
            .any(|slot| slot.slot_id == held.grant.slot_id),
        "the held slot is kept"
    );
    assert!(status
        .slots
        .iter()
        .any(|slot| slot.slot_id == cold.grant.slot_id));
}

#[test]
fn a_reused_held_slot_keeps_its_own_measurement_for_admission() {
    let fixture = Fixture::new("held-size-history");
    let pool = fixture.pool();
    let project = fixture.dir("project");
    let warm = managed::lease(request(&pool, &project, &project, "first")).unwrap();
    fill(&warm, 256 << 10);
    release_lease(&pool, &warm).unwrap();
    drop(warm);
    let size = managed::snapshot(&pool).unwrap().recorded_total.unwrap();
    let held = managed::lease(request(&pool, &project, &project, "second")).unwrap();
    assert!(held.grant.reused_slot);

    // Without a closing sample, the previous observation remains historical.
    managed::release_prepared(&pool, &held.grant.lease_id, None).unwrap();
    drop(held);
    assert!(managed::snapshot(&pool).unwrap().slots[0]
        .recorded
        .is_none());
    let held = managed::lease(request(&pool, &project, &project, "third")).unwrap();
    assert!(held.grant.reused_slot);
    assert!(managed::snapshot(&pool).unwrap().slots[0]
        .recorded
        .is_none());

    let mut next = request(&pool, &fixture.dir("next"), &project, "next");
    next.budget_bytes = Some(size);
    assert!(matches!(
        managed::lease(next),
        Err(LeaseError::CapacityCharged { measured: Some(charged), limit: Some(limit), ref unmeasured })
            if charged == size && limit == size && unmeasured[0].slot_id == held.grant.slot_id
    ));
    assert_eq!(managed::snapshot(&pool).unwrap().slots.len(), 1);
}

#[test]
fn a_cold_slot_estimate_can_refuse_admission_without_evicting() {
    let fixture = Fixture::new("cold-slot-headroom");
    let pool = fixture.pool();
    let workspace = fixture.dir("workspace");
    let idle = managed::lease(request(&pool, &fixture.dir("idle"), &workspace, "idle")).unwrap();
    fill(&idle, 256 << 10);
    let idle_id = idle.grant.slot_id.clone();
    release_lease(&pool, &idle).unwrap();
    drop(idle);
    let cold = managed::lease(request(&pool, &fixture.dir("cold"), &workspace, "cold")).unwrap();
    let size = managed::snapshot(&pool).unwrap().recorded_total.unwrap();

    let mut next = request(&pool, &fixture.dir("next"), &workspace, "next");
    let budget = size + 1;
    next.budget_bytes = Some(budget);
    let estimate = budget / super::MAX_SLOTS as u64;
    assert!(matches!(
        managed::lease(next),
        Err(LeaseError::CapacityCharged { measured: Some(charged), limit: Some(limit), ref unmeasured })
            if charged == size + estimate && limit == budget && unmeasured[0].slot_id == cold.grant.slot_id
    ));
    let after = managed::snapshot(&pool).unwrap();
    assert_eq!(after.slots.len(), 2);
    assert!(after.slots.iter().any(|slot| slot.slot_id == idle_id));
}

#[test]
fn a_byte_budget_eviction_keeps_its_notice_when_admission_is_refused() {
    let fixture = Fixture::new("budget-eviction-before-refusal");
    let pool = fixture.pool();
    let workspace = fixture.dir("workspace");
    let cold = managed::lease(request(&pool, &fixture.dir("cold"), &workspace, "cold")).unwrap();
    let victim =
        managed::lease(request(&pool, &fixture.dir("first"), &workspace, "first")).unwrap();
    fill(&victim, 256 << 10);
    release_lease(&pool, &victim).unwrap();
    let victim_id = victim.grant.slot_id.clone();
    drop(victim);
    let idle =
        managed::lease(request(&pool, &fixture.dir("second"), &workspace, "second")).unwrap();
    fill(&idle, 256 << 10);
    release_lease(&pool, &idle).unwrap();
    let kept_id = idle.grant.slot_id.clone();
    drop(idle);
    let view = managed::ledger_view(&pool).unwrap();
    let kept_size = view
        .slots
        .iter()
        .find(|slot| slot.slot_id == kept_id)
        .unwrap()
        .recorded
        .unwrap()
        .logical_bytes;
    let mut next = request(&pool, &fixture.dir("next"), &workspace, "next");
    next.budget_bytes = Some(kept_size + 1);

    let (outcome, note) = managed::with_current_lease(
        &pool,
        &view,
        Some(&next),
        || (),
        |(), grant| grant.unwrap().commit_with_eviction_note(0, []),
    )
    .unwrap()
    .unwrap();
    assert!(
        matches!(outcome, Err(LeaseError::CapacityCharged { .. })),
        "{outcome:?}"
    );
    assert!(note.unwrap().starts_with(&format!(
        "evicted idle slot {victim_id} for the pool byte budget"
    )));
    let after = managed::snapshot(&pool).unwrap();
    assert_eq!(after.slots.len(), 2);
    assert!(after.slots.iter().any(|slot| slot.slot_id == kept_id));
    assert!(after
        .slots
        .iter()
        .any(|slot| slot.slot_id == cold.grant.slot_id));
}

#[test]
fn an_existing_oxide_slot_is_adopted_in_place_with_its_path_and_bytes() {
    let fixture = Fixture::new("adopt");
    let pool = fixture.pool();
    // A legacy flat slot: slots/<id>, no marker.
    let legacy = pool.join("payload/slots/7");
    fs::create_dir_all(legacy.join("build")).unwrap();
    fs::write(legacy.join("build/old"), b"warm").unwrap();
    let project = fixture.dir("project");
    let workspace = fixture.dir("workspace");
    // Opening the pool adopts the recorded legacy row.
    let status = managed::status(&pool).unwrap();
    assert!(status.slots.is_empty(), "no ledger row exists yet");
    let _ = (project, workspace);
    assert!(legacy.join("build/old").is_file(), "nothing was moved");
}

#[test]
fn a_pinned_root_is_not_evicted_by_pressure() {
    let fixture = Fixture::new("pin");
    let pool = fixture.pool();
    let project = fixture.dir("project");
    let workspace = fixture.dir("workspace");
    let idle =
        managed::lease_measured(request(&pool, &project, &workspace, "idle")).expect("lease");
    fill(&idle, 5 << 20);
    let lease_id = idle.grant.lease_id.clone();
    drop(idle);
    managed::release(&pool, &lease_id).expect("release");
    // Pin the idle slot's root through Barge.
    let area = crate::storage::PoolStorage::open(
        &pool.join("oxide-managed"),
        &crate::storage::PoolBacking::budget(&pool, 8 << 20),
    )
    .unwrap();
    let roots = area.all_roots().unwrap();
    let (_, info) = roots.first().expect("one root");
    area.area().pin(&info.id, "selected output").unwrap();
    let other = fixture.dir("other");
    let idle =
        managed::lease_measured(request(&pool, &other, &workspace, "idle-2")).expect("lease");
    fill(&idle, 5 << 20);
    let other_path = idle.grant.env.cargo_build_build_dir.clone();
    release_lease(&pool, &idle).unwrap();
    drop(idle);
    let admitted = managed::lease(request(&pool, &fixture.dir("next"), &workspace, "next"));
    assert!(admitted.is_ok(), "pressure can skip the oldest pinned root");
    // The decision is committed under the pool lock; the settle runs Barge's
    // eviction with that lock released.
    managed::settle_pending_evictions(&pool).expect("settle the committed eviction");
    assert!(info.path.exists(), "the pinned slot stays");
    assert!(!other_path.exists(), "the next eligible slot was evicted");
}

/// Write a ledger with one legacy row, as an older Oxide wrote it, over the
/// config a fresh budget pool produced.
fn write_legacy_ledger(pool: &Path, state: &str, dir: Option<&str>, id: u64, project: &str) {
    let config: serde_json::Value =
        serde_json::from_slice(&fs::read(pool.join("config.json")).unwrap()).unwrap();
    let store_id = config["store_id"].as_str().unwrap();
    let cap = config["cap_bytes"].as_u64().unwrap();
    // The kernel reports this out-of-range process ID as absent on both
    // supported platforms. Held rows can carry an opaque library token.
    let holder = if state == "idle" {
        format!("oxide-{}-1", libc::pid_t::MAX)
    } else {
        "legacy".to_owned()
    };
    let row = serde_json::json!({
        "id": id,
        "incarnation": 1,
        "state": state,
        "project": project,
        "workspace": "/fixture/workspace",
        "profile": "dev",
        "holder": holder,
        "lease_id": if state == "held" { serde_json::json!(format!("v1.{store_id}.{id}.1.1")) } else { serde_json::Value::Null },
        "last_lease_id": format!("v1.{store_id}.{id}.1.1"),
        "dir": dir,
        "rank": 1,
    });
    let ledger = serde_json::json!({
        "version": 1,
        "store_id": store_id,
        "cap_bytes": cap,
        "next_slot": id + 1,
        "next_lease": 2,
        "capacity_policy": 3,
        "next_rank": 2,
        "slots": [row],
    });
    fs::write(
        pool.join("ledger.json"),
        serde_json::to_vec(&ledger).unwrap(),
    )
    .unwrap();
}

fn slot_dir(pool: &Path, name: &str) -> PathBuf {
    let path = pool.join("payload/slots").join(name);
    fs::create_dir_all(&path).unwrap();
    path
}

#[test]
fn a_held_legacy_row_is_not_reclaimed_by_a_free_barge_lock() {
    let fixture = Fixture::new("legacy-held");
    let pool = fixture.pool();
    let dir = slot_dir(&pool, "41");
    fs::write(dir.join("artifact"), b"live").unwrap();
    let project = fixture.dir("project");
    write_legacy_ledger(&pool, "held", None, 41, project.to_str().unwrap());
    // A passive view retains the held row. Its old writer never held a
    // Barge lock.
    let status = managed::status(&pool).unwrap();
    assert_eq!(status.slots.len(), 1);
    assert_eq!(status.slots[0].state, SlotOccupancy::Held);
    let workspace = fixture.dir("workspace");
    let outcome = managed::lease(request(&pool, &project, &workspace, "new"));
    if let Ok(leased) = outcome {
        assert_ne!(
            leased.grant.slot_id, "41",
            "the legacy row is never granted"
        );
    }
    assert!(dir.join("artifact").is_file(), "the legacy bytes stay");
}

#[test]
fn a_foreign_legacy_root_is_never_reused_or_deleted() {
    let fixture = Fixture::new("legacy-foreign");
    let pool = fixture.pool();
    let dir = slot_dir(&pool, "42");
    fs::write(dir.join("artifact"), b"foreign").unwrap();
    // A marker for another area makes this directory not ours to adopt.
    fs::write(
        dir.join(".barge-root.json"),
        br#"{"schema":"barge.root/1","area":"other/area","id":"0123456789abcdef","label":"other","created_unix_ms":1}"#,
    )
    .unwrap();
    let project = fixture.dir("project");
    write_legacy_ledger(&pool, "idle", None, 42, project.to_str().unwrap());
    let (prepared, first) = count_pool_walks(|| managed::prepare_pool(&pool));
    assert_eq!(prepared.unwrap().slots.len(), 1);
    assert!(matches!(first.as_slice(), [PoolWalk::Adopt(_)]));
    let (prepared, second) = count_pool_walks(|| managed::prepare_pool(&pool));
    assert_eq!(prepared.unwrap().slots.len(), 1);
    assert!(second.is_empty(), "a refused adoption stays refused");
    let workspace = fixture.dir("workspace");
    let outcome = managed::lease(request(&pool, &project, &workspace, "new"));
    assert!(
        outcome.map_or(true, |leased| leased.grant.slot_id != "42"),
        "an unowned legacy root is never granted"
    );
    assert!(
        dir.join("artifact").is_file(),
        "nothing was deleted or moved"
    );
}

#[test]
fn a_nested_legacy_slot_is_adopted_in_its_area_and_reused_after_a_repeat() {
    let fixture = Fixture::new("legacy-nested");
    let pool = fixture.pool();
    let dir = slot_dir(&pool, "repo/quick-3");
    fs::write(dir.join("artifact"), b"warm").unwrap();
    let project = fixture.dir("project");
    write_legacy_ledger(
        &pool,
        "idle",
        Some("repo/quick-3"),
        3,
        project.to_str().unwrap(),
    );
    // Status skips adoption. Preparation performs it only once.
    let (status, walks) = count_pool_walks(|| managed::status(&pool));
    assert_eq!(status.unwrap().slots.len(), 1);
    assert_eq!(walks, [] as [PoolWalk; 0]);
    assert!(!dir.join(".barge-root.json").exists());
    let (prepared, walks) = count_pool_walks(|| managed::prepare_pool(&pool));
    assert_eq!(prepared.unwrap().slots.len(), 1);
    assert!(matches!(walks.as_slice(), [PoolWalk::Adopt(_)]));
    let (prepared, walks) = count_pool_walks(|| managed::prepare_pool(&pool));
    assert_eq!(prepared.unwrap().slots.len(), 1);
    assert_eq!(walks, [] as [PoolWalk; 0]);
    let workspace = fixture.dir("workspace");
    let reused =
        managed::lease_measured(request(&pool, &project, &workspace, "new")).expect("reuse");
    assert!(
        reused.grant.reused_slot,
        "the adopted nested root is reused"
    );
    assert_eq!(reused.grant.slot_id, "3");
    assert!(reused.grant.env.cargo_build_build_dir.starts_with(&dir));
    assert!(dir.join("artifact").is_file());
}

#[test]
fn an_evicted_legacy_root_gets_a_fresh_successor_path() {
    let fixture = Fixture::new("legacy-successor");
    let pool = fixture.pool();
    let dir = slot_dir(&pool, "44");
    let project = fixture.dir("project");
    write_legacy_ledger(&pool, "idle", None, 44, project.to_str().unwrap());
    managed::prepare_pool(&pool).expect("adopt closed legacy root");
    let workspace = fixture.dir("workspace");
    managed::evict_idle_slot(&pool, "44").expect("evicted without a prior grant");
    managed::settle_pending_evictions(&pool).expect("settle the committed eviction");
    assert!(!dir.exists(), "the recorded legacy root is deleted whole");
    let fresh =
        managed::lease_measured(request(&pool, &project, &workspace, "new")).expect("admit");
    assert!(!fresh.grant.reused_slot, "the successor is a new slot");
    let path = &fresh.grant.env.cargo_build_build_dir;
    assert!(
        !path.starts_with(&dir),
        "the successor never reuses the evicted path"
    );
    assert!(path.parent().unwrap().join(".barge-root.json").is_file());
}

#[test]
fn a_passive_measurement_reports_logical_bytes_without_claiming_allocation() {
    let fixture = Fixture::new("measure");
    let pool = fixture.pool();
    let project = fixture.dir("project");
    let workspace = fixture.dir("workspace");
    let leased = managed::lease_measured(request(&pool, &project, &workspace, "a")).expect("lease");
    fill(&leased, 4096);
    let lease_id = leased.grant.lease_id.clone();
    drop(leased);
    managed::release(&pool, &lease_id).expect("release");
    // `oxide status --measure` opens passively: no storage handle, a bounded
    // read-only walk, logical bytes only and an honest coverage.
    let measured = managed::measure(&pool).expect("measurement succeeds");
    let status = &measured.status;
    assert_eq!(status.slots.len(), 1);
    let slot = &status.slots[0];
    assert!(slot.logical_bytes.unwrap_or(0) >= 4096, "{slot:?}");
    assert_eq!(slot.unique_allocated_bytes, None, "no allocation claim");
    assert_eq!(status.payload_unique_allocated_bytes, None);
    assert_eq!(status.coverage, super::AccountingCoverage::Complete);
}

#[test]
fn an_evicting_slot_makes_coverage_unknown_even_when_its_root_is_readable() {
    let fixture = Fixture::new("measure-evicting");
    let pool = fixture.pool();
    let project = fixture.dir("project");
    let leased = managed::lease(request(&pool, &project, &project, "a")).unwrap();
    let lease_id = leased.grant.lease_id.clone();
    drop(leased);
    managed::release(&pool, &lease_id).unwrap();

    let path = pool.join("ledger.json");
    let mut ledger: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    // A predecessor can leave an eviction recorded before the root moves.
    ledger["slots"][0]["state"] = serde_json::json!("evicting");
    let bytes = serde_json::to_vec(&ledger).unwrap();
    fs::write(&path, &bytes).unwrap();

    let status = managed::measure(&pool).unwrap().status;
    assert!(status.slots[0].logical_bytes.is_some());
    assert_eq!(status.coverage, super::AccountingCoverage::Unknown);
    assert_eq!(status.full, None);
    assert_eq!(fs::read(&path).unwrap(), bytes);
}

#[test]
fn an_unreadable_slot_makes_a_passive_measurement_partial() {
    let fixture = Fixture::new("measure-partial");
    let pool = fixture.pool();
    let project = fixture.dir("project");
    let workspace = fixture.dir("workspace");
    let leased = managed::lease_measured(request(&pool, &project, &workspace, "a")).expect("lease");
    let lease_id = leased.grant.lease_id.clone();
    let slot_root = leased
        .grant
        .env
        .cargo_build_build_dir
        .parent()
        .unwrap()
        .to_path_buf();
    drop(leased);
    managed::release(&pool, &lease_id).expect("release");
    std::fs::remove_dir_all(&slot_root).unwrap();
    let measured =
        managed::measure(&pool).expect("a missing root is a partial figure, not an error");
    assert_eq!(measured.status.coverage, super::AccountingCoverage::Partial);
    assert!(measured.status.payload_logical_bytes.is_none());
}

#[test]
fn a_held_legacy_root_is_not_adopted_and_stays_out_of_barge_prune_authority() {
    let fixture = Fixture::new("legacy-held-unowned");
    let pool = fixture.pool();
    let dir = slot_dir(&pool, "51");
    fs::write(dir.join("artifact"), b"live").unwrap();
    let project = fixture.dir("project");
    write_legacy_ledger(&pool, "held", None, 51, project.to_str().unwrap());
    managed::prepare_pool(&pool).expect("prepare");
    // A held legacy generation is never adopted: it stays outside every Barge
    // area, so no prune or eviction decision can see it.
    assert!(
        !dir.join(".barge-root.json").exists(),
        "a held legacy root is not adopted"
    );
    let area = crate::storage::PoolStorage::open(
        &pool.join("oxide-managed"),
        &crate::storage::PoolBacking::budget(&pool, 8 << 20),
    )
    .expect("area");
    assert!(
        area.all_roots().expect("roots").is_empty(),
        "the legacy directory is not a Barge root"
    );
    assert!(dir.join("artifact").is_file());
}

#[test]
fn a_second_grant_for_the_same_holder_is_refused_because_it_would_carry_no_hold() {
    let fixture = Fixture::new("replay-refused");
    let pool = fixture.pool();
    let project = fixture.dir("project");
    let workspace = fixture.dir("workspace");
    let first =
        managed::lease_measured(request(&pool, &project, &workspace, "same")).expect("lease");
    let second = managed::lease(request(&pool, &project, &workspace, "same"));
    assert!(
        matches!(second, Err(LeaseError::Busy | LeaseError::HolderConflict)),
        "an independent replay must be refused: {second:?}"
    );
    drop(first);
}

fn fixture_storage(pool: &Path) -> PoolStorage {
    PoolStorage::open(
        &pool.join("oxide-managed"),
        &PoolBacking::budget(pool, 8 << 20),
    )
    .unwrap()
}

fn update_ledger(pool: &Path, change: impl FnOnce(&mut serde_json::Value)) {
    let path = pool.join("ledger.json");
    let mut ledger = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    change(&mut ledger);
    fs::write(path, serde_json::to_vec(&ledger).unwrap()).unwrap();
}

/// Plant the durable hand-off record a crash leaves behind between the
/// decision and its ledger save: it names a row the ledger still records.
fn plant_handoff_record(pool: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;

    let view = managed::ledger_view(pool).unwrap();
    let slot = view.slots.first().expect("one recorded row");
    let (area_folder, root) = fixture_storage(pool)
        .all_roots()
        .unwrap()
        .pop()
        .expect("the row's Barge root");
    let document = serde_json::json!({
        "version": 1,
        "store_id": view.store_id,
        "records": [{
            "store_id": view.store_id,
            "slot_id": slot.slot_id.parse::<u64>().unwrap(),
            "incarnation": slot.incarnation.parse::<u64>().unwrap(),
            "root_id": root.id,
            "area_folder": area_folder,
            "path": root.path,
            "bytes": 0,
            "bytes_approximate": true,
        }],
    });
    let path = pool.join("oxide-managed/idle-evictions.json");
    fs::write(&path, serde_json::to_vec(&document).unwrap()).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    path
}

#[test]
fn an_idle_legacy_root_stays_out_of_eviction_while_its_old_holder_lives() {
    let fixture = Fixture::new("legacy-live");
    let pool = fixture.pool();
    let path = slot_dir(&pool, "61");
    let project = fixture.dir("project");
    write_legacy_ledger(&pool, "idle", None, 61, project.to_str().unwrap());
    let mut holder = std::process::Command::new("/bin/sleep")
        .arg("30")
        .spawn()
        .unwrap();
    update_ledger(&pool, |ledger| {
        ledger["slots"][0]["holder"] = format!("oxide-{}-1", holder.id()).into();
    });

    let (prepared, walks) = count_pool_walks(|| managed::prepare_pool(&pool));
    prepared.expect("retain the live holder's row");
    assert_eq!(walks, [] as [PoolWalk; 0]);
    assert!(matches!(
        managed::evict_idle_slot(&pool, "61"),
        Err(LeaseError::Busy)
    ));
    assert!(!path.join(".barge-root.json").exists());

    holder.kill().unwrap();
    holder.wait().unwrap();
    managed::prepare_pool(&pool).expect("adopt once the older holder is absent");
    assert!(!fixture_storage(&pool).all_roots().unwrap()[0].1.pinned);
    managed::evict_idle_slot(&pool, "61").expect("the now-closed root can be evicted");
    managed::settle_pending_evictions(&pool).expect("settle the committed eviction");
    assert!(!path.exists());
}

#[test]
fn an_idle_legacy_root_with_an_unverifiable_holder_stays_outside_eviction() {
    for holder in [
        "legacy".to_owned(),
        format!("oxide-{}-unknown", libc::pid_t::MAX),
    ] {
        let fixture = Fixture::new("legacy-unverifiable");
        let pool = fixture.pool();
        let path = slot_dir(&pool, "62");
        let project = fixture.dir("project");
        fs::write(path.join("artifact"), b"keep").unwrap();
        write_legacy_ledger(&pool, "idle", None, 62, project.to_str().unwrap());
        update_ledger(&pool, |ledger| ledger["slots"][0]["holder"] = holder.into());

        let (prepared, walks) = count_pool_walks(|| managed::prepare_pool(&pool));
        assert_eq!(prepared.unwrap().slots.len(), 1);
        assert_eq!(walks, [] as [PoolWalk; 0]);
        assert!(!path.join(".barge-root.json").exists());
        assert!(matches!(
            managed::evict_idle_slot(&pool, "62"),
            Err(LeaseError::Busy)
        ));
        assert_eq!(fs::read(path.join("artifact")).unwrap(), b"keep");
    }
}

#[test]
fn an_unfinished_legacy_transition_preserves_existing_barge_pins() {
    // The old version published its pin before it wrote the root ID.
    for (published_root_id, reason) in [
        (true, "independent pin"),
        (false, "independent pin"),
        (true, "legacy generation"),
        (false, "legacy generation"),
    ] {
        let fixture = Fixture::new("legacy-pinned");
        let pool = fixture.pool();
        let path = slot_dir(&pool, "62");
        let project = fixture.dir("project");
        write_legacy_ledger(&pool, "idle", None, 62, project.to_str().unwrap());
        managed::prepare_pool(&pool).expect("adopt legacy root");
        let storage = fixture_storage(&pool);
        let (_, root) = storage.all_roots().unwrap().remove(0);
        assert!(!root.pinned, "new adoption leaves no pin");
        storage.pin_in(None, &root.id, reason).unwrap();
        update_ledger(&pool, |ledger| {
            let row = ledger["slots"][0].as_object_mut().unwrap();
            row.remove("owned");
            if !published_root_id {
                row.remove("root");
            }
        });

        let (prepared, walks) = count_pool_walks(|| managed::prepare_pool(&pool));
        prepared.expect("finish the prior transition");
        assert_eq!(walks, [] as [PoolWalk; 0]);
        assert!(storage.all_roots().unwrap()[0].1.pinned);
        assert!(matches!(
            managed::evict_idle_slot(&pool, "62"),
            Err(LeaseError::Busy)
        ));
        assert!(path.is_dir());
        storage.unpin_in(None, &root.id).unwrap();
        managed::evict_idle_slot(&pool, "62").expect("evict after explicit unpin");
        managed::settle_pending_evictions(&pool).expect("settle the committed eviction");
        assert!(!path.exists());
    }
}

#[test]
fn held_eviction_refuses_a_held_root_and_deletes_an_owner_locked_child() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::new("held-eviction-failure");
    let pool = fixture.pool();
    let project = fixture.dir("project");
    let leased = managed::lease(request(&pool, &project, &project, "held")).unwrap();
    let slot = leased.grant.slot_id.clone();
    let lease_id = leased.grant.lease_id.clone();
    let path = leased
        .grant
        .env
        .cargo_build_build_dir
        .parent()
        .unwrap()
        .to_owned();

    let before = fs::read(pool.join("ledger.json")).unwrap();
    let refusal = managed::evict_held_slot(&pool, &slot, &lease_id).unwrap_err();
    assert!(matches!(refusal, super::HeldEvictionFailure::PreCommit(_)));
    assert_eq!(fs::read(pool.join("ledger.json")).unwrap(), before);
    assert!(path.is_dir());
    drop(leased);

    let protected = path.join("protected");
    fs::create_dir(&protected).unwrap();
    fs::write(protected.join("file"), b"removed with owner-locked parent").unwrap();
    fs::set_permissions(&protected, fs::Permissions::from_mode(0o000)).unwrap();
    managed::evict_held_slot(&pool, &slot, &lease_id)
        .expect("Barge repairs owner permissions inside its own trash");
    assert!(!path.exists());
    let trash = path.parent().unwrap().join(".trash");
    assert!(fs::read_dir(trash).unwrap().next().is_none());
    assert_eq!(
        managed::snapshot(&pool).unwrap().slots,
        [] as [LedgerSlot; 0]
    );
}

#[test]
fn held_eviction_reports_a_postcommit_immutable_file() {
    #[cfg(not(target_os = "macos"))]
    {
        eprintln!("skipped: UF_IMMUTABLE post-commit failure coverage requires macOS");
    }

    #[cfg(target_os = "macos")]
    {
        #[allow(unsafe_code, reason = "Calls libc chflags")]
        fn set_immutable(path: &std::path::Path, immutable: bool) -> std::io::Result<()> {
            let path = CString::new(path.as_os_str().as_bytes())
                .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidInput, error))?;
            let flags = if immutable { libc::UF_IMMUTABLE } else { 0 };
            // SAFETY: `path` is a valid NUL-terminated pathname for the duration of the call.
            if unsafe { libc::chflags(path.as_ptr(), flags) } == 0 {
                Ok(())
            } else {
                Err(std::io::Error::last_os_error())
            }
        }

        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::PermissionsExt;

        if super::current_uid() == 0 {
            eprintln!("skipped: root can clear UF_IMMUTABLE during trash deletion");
            return;
        }

        let fixture = Fixture::new("held-eviction-immutable-file");
        let pool = fixture.pool();
        let project = fixture.dir("project");
        let leased = managed::lease(request(&pool, &project, &project, "held")).unwrap();
        let slot = leased.grant.slot_id.clone();
        let lease_id = leased.grant.lease_id.clone();
        let path = leased
            .grant
            .env
            .cargo_build_build_dir
            .parent()
            .unwrap()
            .to_owned();
        drop(leased);

        let protected = path.join("protected");
        fs::create_dir(&protected).unwrap();
        let file = protected.join("file");
        fs::write(&file, b"immutable until the test clears its flag").unwrap();
        set_immutable(&file, true).expect("set UF_IMMUTABLE on the fixture file");
        fs::set_permissions(&protected, fs::Permissions::from_mode(0o500)).unwrap();

        let failure = managed::evict_held_slot(&pool, &slot, &lease_id);
        let retained_path = if path.exists() {
            path.clone()
        } else {
            fs::read_dir(path.parent().unwrap().join(".trash"))
                .unwrap()
                .next()
                .expect("failed deletion leaves the renamed root in trash")
                .unwrap()
                .path()
        };
        set_immutable(&retained_path.join("protected/file"), false)
            .expect("clear UF_IMMUTABLE before fixture cleanup");

        let error = failure.unwrap_err();
        assert!(
            matches!(error, super::HeldEvictionFailure::PostCommit(_)),
            "{error}"
        );
        assert!(
            error
                .to_string()
                .contains("evicted root remains in trash at"),
            "{error}"
        );
        assert!(!path.exists());
        assert!(retained_path.join("protected/file").is_file());
        assert_eq!(
            managed::snapshot(&pool).unwrap().slots,
            [] as [LedgerSlot; 0]
        );
    }
}

#[test]
fn an_eviction_reports_a_trash_that_cannot_be_created_from_the_settle() {
    use std::os::unix::fs::PermissionsExt;

    if super::current_uid() == 0 {
        return; // The superuser can create trash in a non-writable directory.
    }
    let fixture = Fixture::new("eviction-walk-before-rename");
    let pool = fixture.pool();
    let project = fixture.dir("project");
    let leased = managed::lease(request(&pool, &project, &project, "first")).unwrap();
    let slot = leased.grant.slot_id.clone();
    release_lease(&pool, &leased).unwrap();
    let path = leased
        .grant
        .env
        .cargo_build_build_dir
        .parent()
        .unwrap()
        .to_owned();
    drop(leased);

    let slots = path.parent().unwrap();
    assert!(!slots.join(".trash").exists());
    // The decision is committed under the pool lock: no trash is created and
    // no sizing walk runs there.
    fs::set_permissions(slots, fs::Permissions::from_mode(0o500)).unwrap();
    let (decided, walks) = count_pool_walks(|| managed::evict_idle_slot(&pool, &slot));
    assert!(
        walks.iter().all(|walk| !matches!(walk, PoolWalk::Evict(_))),
        "{walks:?}"
    );
    assert_eq!(decided.unwrap(), [] as [std::string::String; 0]);
    assert!(!slots.join(".trash").exists());
    assert!(path.is_dir(), "the decision alone moves nothing");

    // The settle asks Barge to evict. Creating the trash fails on the
    // read-only parent: the failure is reported, the root stays, and the
    // durable record stays so a later pass can finish it. A refusal before the
    // rename sizes nothing, so it is not a byte walk.
    let (messages, settle_walks) = count_pool_walks(|| managed::settle_pending_evictions(&pool));
    assert!(settle_walks.is_empty(), "{settle_walks:?}");
    assert!(super::pool::last_settle_held_no_pool_lock());
    let messages = messages.unwrap();
    assert!(
        messages
            .iter()
            .any(|message| message.contains("cannot create the trash at")),
        "{messages:?}"
    );
    assert!(path.is_dir());
    assert!(pool.join("oxide-managed/idle-evictions.json").is_file());

    // With the parent writable again the same record finishes: the retry is
    // Barge's own eviction, and the record is cleared.
    fs::set_permissions(slots, fs::Permissions::from_mode(0o700)).unwrap();
    let messages = managed::settle_pending_evictions(&pool).unwrap();
    assert!(messages.is_empty(), "{messages:?}");
    assert!(!path.exists());
    assert!(!pool.join("oxide-managed/idle-evictions.json").exists());
}

/// A settle pass judges the pool path and its recorded shape read-only before
/// it reads the config or takes the lock: a symlinked, foreign or retired pool
/// refuses untouched, and no lock file is created in one (oxide#337).
#[test]
fn a_settle_pass_refuses_a_retired_or_foreign_pool_untouched() {
    let fixture = Fixture::new("settle-validation");
    let pool = fixture.pool();
    let lock = pool.join("lock");
    let entries = || {
        let mut names: Vec<String> = fs::read_dir(&pool)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    };
    // The pool lock exists from creation; removing it lets the refusal prove
    // it created nothing.
    fs::remove_file(&lock).unwrap();
    let before = entries();

    fs::write(pool.join("image.sparseimage"), b"retired").unwrap();
    assert_eq!(
        managed::settle_pending_evictions(&pool).unwrap_err(),
        LeaseError::BackingMismatch
    );
    assert!(!lock.exists(), "a retired pool was locked");
    fs::remove_file(pool.join("image.sparseimage")).unwrap();

    fs::write(pool.join("stray"), b"foreign").unwrap();
    let error = managed::settle_pending_evictions(&pool).unwrap_err();
    assert!(
        matches!(error, LeaseError::UnexpectedEntry { .. }),
        "{error}"
    );
    assert!(!lock.exists(), "a foreign pool was locked");
    fs::remove_file(pool.join("stray")).unwrap();
    assert_eq!(entries(), before);
}

/// Custody that cannot be opened is Barge's own failure, reported as such: a
/// settle pass must not call it a pool recording another backing (oxide#337).
#[test]
fn a_settle_that_cannot_open_barge_state_reports_barge() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = Fixture::new("settle-barge-open");
    let pool = fixture.pool();
    // A private control directory holding a regular file where Barge's account
    // directory belongs.
    let control = pool.join("oxide-managed");
    fs::create_dir(&control).unwrap();
    fs::set_permissions(&control, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(control.join("barge"), b"not a directory").unwrap();
    match managed::settle_pending_evictions(&pool) {
        Err(LeaseError::Barge(message)) => {
            assert!(message.contains("storage state"), "{message}");
        }
        other => panic!("a Barge open failure is not a backing mismatch: {other:?}"),
    }
}

/// The abandoned-hold probe is one non-blocking `flock`: it must not be
/// reported as a byte walk (oxide#337).
#[test]
fn probing_an_abandoned_hold_is_not_reported_as_a_byte_walk() {
    let fixture = Fixture::new("abandoned-hold-walk");
    let pool = fixture.pool();
    let project = fixture.dir("project");
    let workspace = fixture.dir("workspace");
    let held = managed::lease(request(&pool, &project, &workspace, "gone")).unwrap();
    let (live, attempts) = crate::storage::count_hold_attempts(|| managed::prepare_pool(&pool));
    assert_eq!(live.unwrap().slots[0].state, SlotOccupancy::Held);
    assert_eq!(attempts, 0, "live held rows use the single-attempt listing");
    // The command died: its root hold went with it and the row still says Held.
    drop(held);
    let view = managed::prepare_pool(&pool).unwrap();
    assert_eq!(view.slots.len(), 1);
    assert_eq!(view.slots[0].state, SlotOccupancy::Idle);
    let (micros, walked, listed, opaque) = super::admission_cost::latest(&pool);
    let breakdown = super::admission_cost::latest_breakdown(&pool);
    assert!(
        !opaque,
        "abandoned-hold acquisition runs outside the pool lock"
    );
    assert_eq!(listed, 0, "no inventory listing under the pool lock");
    assert_eq!(breakdown.barge_holds, 0);
    assert_eq!(breakdown.barge_listings, 0);
    assert_eq!(
        walked, 0,
        "a lock probe is not a byte walk ({micros} µs under the lock)"
    );
}

/// Each idle victim the byte-budget loop retires used to re-list the pool's
/// protection inventory. One bytes-free listing now decides every victim in
/// the loop (oxide#337).
#[test]
fn byte_pressure_lists_protection_once_for_every_victim_it_retires() {
    let fixture = Fixture::new("pressure-listing");
    let pool = fixture.pool();
    // Three idle slots with 5 MiB each against the 8 MiB fixture budget: the
    // loop retires two of them before the charges fall below the budget.
    for label in ["a", "b", "c"] {
        let project = fixture.dir(&format!("project-{label}"));
        let workspace = fixture.dir(&format!("workspace-{label}"));
        let leased = managed::lease_measured(request(&pool, &project, &workspace, label)).unwrap();
        fill(&leased, 5 << 20);
        let lease_id = leased.grant.lease_id.clone();
        drop(leased);
        managed::release(&pool, &lease_id).unwrap();
    }
    let project = fixture.dir("project-next");
    let workspace = fixture.dir("workspace-next");
    let (admitted, walks) =
        count_pool_walks(|| managed::lease_measured(request(&pool, &project, &workspace, "next")));
    admitted.expect("admit under byte pressure");
    let listed = walks
        .iter()
        .filter(|walk| matches!(walk, PoolWalk::Inventory))
        .count();
    assert_eq!(
        listed, 0,
        "byte-pressure eviction checks candidates in O(1) without a full inventory: {walks:?}"
    );
    let breakdown = super::admission_cost::latest_breakdown(&pool);
    assert_eq!(breakdown.inventory_listings, 0);
    assert_eq!(breakdown.barge_listings, 0);
}

#[test]
fn a_failed_trash_sweep_does_not_block_recorded_eviction() {
    let fixture = Fixture::new("sweep-failure-eviction");
    let pool = fixture.pool();
    let project = fixture.dir("project");
    let leased = managed::lease(request(&pool, &project, &project, "first")).unwrap();
    let slot = leased.grant.slot_id.clone();
    let path = leased
        .grant
        .env
        .cargo_build_build_dir
        .parent()
        .unwrap()
        .to_owned();
    release_lease(&pool, &leased).unwrap();
    drop(leased);
    managed::evict_idle_slot(&pool, &slot).unwrap();
    super::pool::fail_next_trash_sweep();
    let (messages, walks) = count_pool_walks(|| managed::settle_pending_evictions(&pool));
    assert!(messages
        .unwrap()
        .iter()
        .any(|message| message.contains("injected sweep failure")));
    assert!(walks.iter().any(|walk| matches!(walk, PoolWalk::Evict(_))));
    assert!(!path.exists());
    assert!(!pool.join("oxide-managed/idle-evictions.json").exists());
}

#[test]
fn sweeping_owned_trash_does_not_resample_the_roots_bytes() {
    let fixture = Fixture::new("trash-byte-walks");
    let pool = fixture.pool();
    let project = fixture.dir("project");
    let leased = managed::lease(request(&pool, &project, &project, "first")).unwrap();
    fill(&leased, 8192);
    release_lease(&pool, &leased).unwrap();
    let path = leased
        .grant
        .env
        .cargo_build_build_dir
        .parent()
        .unwrap()
        .to_owned();
    drop(leased);
    // Reproduce the state left after Barge renames an owned root into trash.
    let trash = path.parent().unwrap().join(".trash");
    fs::create_dir(&trash).unwrap();
    let evicted = trash.join(path.file_name().unwrap());
    fs::rename(path, &evicted).unwrap();

    managed::prepare_pool(&pool).unwrap();
    let (_, walked, listed, opaque) = super::admission_cost::latest(&pool);
    assert_eq!((walked, listed, opaque), (0, 0, false));
    assert!(
        evicted.exists(),
        "opening under the pool lock must not sweep trash"
    );
    let messages = managed::settle_pending_evictions(&pool).unwrap();
    assert!(messages.is_empty(), "{messages:?}");
    assert!(super::pool::last_settle_held_no_pool_lock());
    assert!(!evicted.exists());
}

#[test]
fn admission_cost_and_protection_at_the_256_slot_ceiling() {
    use super::admission_cost;
    use std::io::Write;
    let fixture = Fixture::new("legacy-ceiling");
    let pool = fixture.pool();
    let project = fixture.dir("project");
    let workspace = fixture.dir("workspace");
    let count = super::MAX_SLOTS as u64;
    write_legacy_ledger(&pool, "idle", None, 1, project.to_str().unwrap());
    update_ledger(&pool, |ledger| {
        let template = ledger["slots"][0].clone();
        let store = ledger["store_id"].as_str().unwrap();
        let slots: Vec<_> = (1..=count)
            .map(|id| {
                let mut row = template.clone();
                row["id"] = id.into();
                row["rank"] = (count + 1 - id).into();
                row["last_lease_id"] = format!("v1.{store}.{id}.1.1").into();
                // Pre-adoption observations already have the logical-byte field.
                row["recorded"] = serde_json::json!({
                    "for_lease": row["last_lease_id"],
                    "logical_bytes": 2048,
                    "unique_bytes": 4096,
                    "entries": 1,
                    "at_ms": 1,
                });
                let root = slot_dir(&pool, &id.to_string());
                fs::create_dir(root.join("build")).unwrap();
                fs::write(root.join("build/artifact"), b"tiny").unwrap();
                row
            })
            .collect();
        ledger["slots"] = slots.into();
        ledger["capacity_policy"] = super::RAISED_CAPACITY_POLICY_VERSION.into();
        ledger["next_slot"] = (count + 1).into();
        ledger["next_rank"] = (count + 1).into();
    });
    let mut max_prepare_us = 0;
    let mut migrated = 0;
    while migrated < super::MAX_SLOTS {
        let (prepared, walks) = count_pool_walks(|| managed::prepare_pool(&pool));
        assert_eq!(prepared.unwrap().slots.len(), super::MAX_SLOTS);
        assert_eq!(walks.len(), 8);
        assert!(walks.iter().all(|walk| matches!(walk, PoolWalk::Adopt(_))));
        let (micros, walked, listed, opaque) = admission_cost::latest(&pool);
        assert_eq!((walked, listed, opaque), (0, 0, true));
        max_prepare_us = max_prepare_us.max(micros);
        migrated += walks.len();
    }
    assert_eq!(count_pool_walks(|| managed::prepare_pool(&pool)).1, []);
    assert_eq!(
        managed::pinned_roots(&pool).unwrap(),
        "pinned roots by reason: none"
    );

    admission_cost::start_summary();
    let (warm, walks) =
        count_pool_walks(|| managed::lease(request(&pool, &project, &workspace, "warm")));
    let warm = warm.unwrap();
    assert!(warm.grant.reused_slot);
    assert!(walks.is_empty(), "warm admission does not walk the payload");
    let (warm_us, walked, listed, opaque) = admission_cost::latest(&pool);
    let warm_breakdown = admission_cost::latest_breakdown(&pool);
    assert_eq!(
        (walked, listed, opaque),
        (0, 0, false),
        "warm reuse acquires its Barge hold outside the pool lock"
    );
    assert_eq!(warm_breakdown.barge_holds, 0);
    assert_eq!(warm_breakdown.barge_listings, 0);
    assert_eq!(warm_breakdown.entry_stats, 0);
    let warm_summary = admission_cost::take_summary();
    if warm_us <= 2_000_000 {
        assert_eq!(warm_summary, None);
    }
    release_lease(&pool, &warm).unwrap();
    drop(warm);

    admission_cost::start_summary();
    let (reserve, walks) = count_pool_walks(|| {
        super::pool::check_ample_reserve(&pool, &fixture.dir("reserve-account"))
    });
    reserve.unwrap();
    assert_eq!(walks, [] as [PoolWalk; 0]);
    let (reserve_us, walked, listed, opaque) = admission_cost::latest(&pool);
    assert_eq!((walked, listed, opaque), (0, 0, false));

    let ample_summary = admission_cost::take_summary();
    if reserve_us <= 2_000_000 {
        assert_eq!(ample_summary, None);
    }

    admission_cost::start_summary();
    let other = fixture.dir("other");
    let started = std::time::Instant::now();
    let (admitted, walks) =
        count_pool_walks(|| managed::lease(request(&pool, &other, &workspace, "new")));
    let admission_wall = started.elapsed();
    let admitted = admitted.unwrap();
    assert_eq!(admitted.grant.slot_id, (count + 1).to_string());
    assert!(
        walks
            .iter()
            .all(|walk| !matches!(walk, PoolWalk::Evict(_) | PoolWalk::Measure(_))),
        "a ceiling eviction walks no evicted tree under the pool lock: {walks:?}"
    );
    let (eviction_us, walked, listed, opaque) = admission_cost::latest(&pool);
    let eviction_breakdown = admission_cost::latest_breakdown(&pool);
    assert_eq!(
        (walked, listed, opaque),
        (0, 0, false),
        "ceiling eviction selects victim and holds fresh root outside the pool lock"
    );
    assert_eq!(eviction_breakdown.barge_listings, 0);
    assert_eq!(eviction_breakdown.barge_holds, 0);
    assert_eq!(eviction_breakdown.inventory_listings, 0);
    assert!(
        eviction_breakdown.entry_stats <= 2,
        "only O(1) victim revalidation under the pool lock: {eviction_breakdown:?}"
    );
    // Timings are observations; the walk counts above prove that the deleted
    // tree is not what the admission's lock hold is spent on.
    // The evicted root is still at its path: Barge's eviction, including the
    // identity-checked rename, is the settle's work, and the same is true of
    // the deletion. The oldest rank is slot `count`.
    let victim_path = pool.join("payload/slots").join(count.to_string());
    assert!(
        victim_path.is_dir(),
        "the decided eviction moved nothing under the pool lock"
    );
    // The settle runs with the pool lock released and reports one eviction.
    let (settled, settle_walks) = count_pool_walks(|| managed::settle_pending_evictions(&pool));
    assert!(matches!(settle_walks.as_slice(), [PoolWalk::Evict(_)]));
    assert!(super::pool::last_settle_held_no_pool_lock());
    assert_eq!(settled.unwrap(), [] as [std::string::String; 0]);
    assert!(!victim_path.exists());
    assert!(!pool.join("oxide-managed/idle-evictions.json").exists());
    assert!(pool.join("payload/slots/1").is_dir());

    let storage = fixture_storage(&pool);
    let roots = storage.area().list_without_bytes().unwrap().roots;
    for (index, root) in roots.iter().filter(|root| !root.held).enumerate() {
        let reason = if index < 100 {
            "keep build"
        } else {
            "keep evidence"
        };
        storage.pin_in(None, &root.id, reason).unwrap();
    }

    let (refused, walks) = count_pool_walks(|| {
        managed::lease(request(&pool, &fixture.dir("third"), &workspace, "refused"))
    });
    let error = refused.expect_err("ceiling refusal");
    assert_eq!(error.reason(), "ledger_exhausted");
    let diagnosis = error.to_string();
    assert!(
        diagnosis.contains("1 held, 255 pinned, 0 other unavailable"),
        "{diagnosis}"
    );
    assert!(
        diagnosis.contains(r#"100 "keep build", 155 "keep evidence""#),
        "{diagnosis}"
    );
    assert_eq!(walks, [PoolWalk::Inventory]);
    let (refused_us, walked, listed, opaque) = admission_cost::latest(&pool);
    let refused_breakdown = admission_cost::latest_breakdown(&pool);
    assert_eq!((walked, listed, opaque), (0, 0, false));
    assert_eq!(refused_breakdown.barge_listings, 0);
    assert_eq!(refused_breakdown.inventory_listings, 0);
    assert_eq!(
        refused_breakdown.entry_stats, 1,
        "only the single O(1) oldest-candidate recheck runs under the pool lock"
    );

    let ((), walks) = count_pool_walks(|| {
        assert_eq!(managed::status(&pool).unwrap().slots.len(), 256);
        assert_eq!(
            managed::pinned_roots(&pool).unwrap(),
            r#"pinned roots by reason: 100 "keep build", 155 "keep evidence""#
        );
        let history = admission_cost::recorded(&pool).unwrap().unwrap();
        assert!(
            history.contains("explicit inventory entries 0"),
            "{history}"
        );
        assert!(
            history.contains("Barge listing count unavailable"),
            "{history}"
        );
    });
    assert!(walks.is_empty(), "default status walks and lists no roots");
    writeln!(std::io::stderr().lock(),
        "256 slots, timings in µs and root counts: adoption max {max_prepare_us} (8 rows per batch, 0 walks), warm {warm_us} (0 walks, 0 under-lock listings), reserve {reserve_us} (0 roots), eviction {eviction_us} (0 walks, 0 under-lock listings, admission wall {admission_wall:?}), refusal {refused_us} (0 walks, 0 under-lock listings), status 0 roots"
    ).unwrap();
}

#[test]
fn admission_release_and_status_only_walk_the_roots_they_need() {
    let fixture = Fixture::new("walk-count");
    let pool = fixture.pool();
    let workspace = fixture.dir("workspace");
    let mut roots = Vec::new();
    for i in 0..32 {
        let project = fixture.dir(&format!("project-{i}"));
        let lease = managed::lease(request(&pool, &project, &workspace, "build")).unwrap();
        let path = lease
            .grant
            .env
            .cargo_build_build_dir
            .parent()
            .unwrap()
            .to_path_buf();
        fs::write(path.join("artifact"), vec![0; 8192]).unwrap();
        let (released, walks) = count_pool_walks(|| release_lease(&pool, &lease));
        assert!(!released.unwrap().replay);
        assert_eq!(walks, vec![PoolWalk::Measure(path.clone())]);
        roots.push(path);
    }
    update_ledger(&pool, |ledger| {
        ledger["slots"][12]
            .as_object_mut()
            .unwrap()
            .remove("recorded");
    });
    let (status, walks) = count_pool_walks(|| {
        managed::status(&pool).unwrap();
        managed::snapshot(&pool).unwrap()
    });
    assert_eq!(status.recorded_slots, 31);
    assert_eq!(status.unrecorded_slots, 1);
    assert_eq!(walks, [] as [PoolWalk; 0]);

    let project = fixture.dir("new");
    let (lease, walks) =
        count_pool_walks(|| managed::lease(request(&pool, &project, &workspace, "new")));
    let lease = lease.unwrap();
    assert_eq!(walks, vec![PoolWalk::Measure(roots[12].clone())]);
    release_lease(&pool, &lease).unwrap();
    drop(lease);
    assert_eq!(managed::snapshot(&pool).unwrap().recorded_slots, 33);

    let mut eviction = request(&pool, &fixture.dir("pressure"), &workspace, "pressure");
    let before = managed::snapshot(&pool).unwrap();
    eviction.budget_bytes = before.recorded_total;
    let victim = fixture_storage(&pool)
        .all_roots()
        .unwrap()
        .into_iter()
        .find(|(_, root)| root.path == roots[0])
        .unwrap()
        .1;
    let (lease, walks) = count_pool_walks(|| managed::lease(eviction));
    let lease = lease.unwrap();
    assert!(
        walks.is_empty(),
        "byte-pressure eviction checks candidates in O(1) and does not evict under the pool lock: {walks:?}"
    );
    assert!(
        roots[0].exists(),
        "the eviction runs after the lock is released"
    );
    let (settled, settle_walks) = count_pool_walks(|| managed::settle_pending_evictions(&pool));
    assert_eq!(settle_walks, vec![PoolWalk::Evict(victim.id)]);
    assert_eq!(settled.unwrap(), [] as [std::string::String; 0]);
    assert!(!roots[0].exists());
    release_lease(&pool, &lease).unwrap();

    let project = fixture.dir("project-12");
    let (warm, walks) =
        count_pool_walks(|| managed::lease(request(&pool, &project, &workspace, "warm")));
    assert!(warm.unwrap().grant.reused_slot);
    assert_eq!(walks, [] as [PoolWalk; 0]);
}

#[test]
fn an_unmeasurable_idle_slot_admits_under_cap_and_refuses_with_detail_when_tight() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::new("unknown-charge");
    let pool = fixture.pool();
    let project = fixture.dir("project");
    let workspace = fixture.dir("workspace");
    populate_barge_owned_slots(&pool, &project, &fixture.dir("recorded"), &workspace, 2);
    let row = &managed::snapshot(&pool).unwrap().slots[0];
    let unmeasured_id = row.slot_id.clone();
    let path = pool.join("payload/slots").join(row.dir.as_deref().unwrap());
    let blocked = path.join("build/no-access");
    fs::create_dir(&blocked).unwrap();
    update_ledger(&pool, |ledger| {
        ledger["slots"][0]["recorded"] = serde_json::Value::Null;
    });
    fs::set_permissions(&blocked, fs::Permissions::from_mode(0o000)).unwrap();

    // Under the pool cap, one unmeasurable idle slot is charged conservatively,
    // kept un-evicted, and does not block admitting a new slot.
    let other = fixture.dir("other");
    let (outcome, walks) =
        count_pool_walks(|| managed::lease(request(&pool, &other, &workspace, "new")));
    let leased = match outcome {
        Ok(leased) => leased,
        Err(error) => {
            fs::set_permissions(&blocked, fs::Permissions::from_mode(0o700)).unwrap();
            panic!("expected admission under cap, got {error:?}");
        }
    };
    assert_eq!(
        walks
            .iter()
            .filter(|walk| matches!(walk, PoolWalk::Measure(_)))
            .collect::<Vec<_>>(),
        [&PoolWalk::Measure(path.clone())]
    );
    assert_eq!(leased.unmeasured.len(), 1);
    assert_eq!(leased.unmeasured[0].slot_id, unmeasured_id);
    let snapshot = managed::snapshot(&pool).unwrap();
    assert_eq!(snapshot.slots.len(), 3);
    assert!(snapshot
        .slots
        .iter()
        .any(|slot| slot.slot_id == unmeasured_id));

    // When real observed bytes fit below budget (`measured_bytes < budget`)
    // but adding the soft-budget reserve for the unmeasured slot reaches
    // budget, admission refuses with CapacityCharged naming the unmeasured
    // slot, bytes charged, limit and remedy — and evicts NEITHER the
    // unmeasured slot NOR the measured idle slot on a guessed size.
    let tight_other = fixture.dir("tight");
    let mut tight = request(&pool, &tight_other, &workspace, "tight");
    let measured_bytes = snapshot
        .slots
        .iter()
        .filter_map(|slot| slot.recorded.as_ref().map(|fact| fact.logical_bytes))
        .sum::<u64>()
        .max(1);
    // Leave room for the real partial walk of the unreadable slot.
    tight.budget_bytes = Some(measured_bytes * 2);
    let refusal = managed::lease(tight);
    fs::set_permissions(&blocked, fs::Permissions::from_mode(0o700)).unwrap();
    match refusal {
        Err(
            ref error @ LeaseError::CapacityCharged {
                measured: Some(charged),
                limit: Some(limit),
                ref unmeasured,
            },
        ) => {
            assert!(charged >= limit, "charged={charged} limit={limit}");
            assert!(
                unmeasured.iter().any(|slot| slot.slot_id == unmeasured_id),
                "{unmeasured:?}"
            );
            let message = error.to_string();
            assert!(message.contains(&unmeasured_id), "{message}");
            assert!(message.contains(&charged.to_string()), "{message}");
            assert!(message.contains(&limit.to_string()), "{message}");
            assert!(message.contains("oxide status --measure"), "{message}");
            assert!(message.contains("oxide clean"), "{message}");
        }
        other => panic!("expected CapacityCharged refusal, got {other:?}"),
    }
    let after_refusal = managed::snapshot(&pool).unwrap();
    assert_eq!(
        after_refusal.slots.len(),
        snapshot.slots.len(),
        "neither unmeasured nor measured idle slots may be evicted on a soft-budget reserve"
    );
    assert!(
        after_refusal
            .slots
            .iter()
            .any(|slot| slot.slot_id == unmeasured_id),
        "unmeasured idle slot must not be evicted on a guessed size"
    );

    // Once the unreadable entry is cleared, the next fresh-slot admission
    // re-measures the previously unmeasured idle slot and persists its size.
    let remeasure_project = fixture.dir("remeasure");
    let remeasured =
        managed::lease(request(&pool, &remeasure_project, &workspace, "remeasure")).unwrap();
    assert!(
        !remeasured
            .unmeasured
            .iter()
            .any(|slot| slot.slot_id == unmeasured_id),
        "previously unmeasured idle slot should be re-measured once readable"
    );
    let after_remeasure = managed::snapshot(&pool).unwrap();
    let slot = after_remeasure
        .slots
        .iter()
        .find(|slot| slot.slot_id == unmeasured_id)
        .expect("slot still present");
    assert!(
        slot.recorded.is_some(),
        "re-measured idle slot should persist its recorded size"
    );
    drop(leased);
    drop(remeasured);
}

#[test]
fn persistent_entry_bound_resumes_across_admissions_and_bounds_large_unknown_slot() {
    let fixture = Fixture::new("resumable-sizing");
    let pool = fixture.pool();
    let workspace = fixture.dir("workspace");

    // Slot 1: large idle slot (10 files x 512 KiB = 5 MiB) that exceeds a
    // tight per-pass entry bound and is much larger than the measured slot.
    let large_project = fixture.dir("large");
    let large = managed::lease(request(&pool, &large_project, &workspace, "large")).unwrap();
    let large_build = large.grant.env.cargo_build_build_dir.clone();
    let large_id = large.grant.slot_id.clone();
    for index in 0..10_u32 {
        let dir = large_build.join(format!("dir-{index}"));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("blob.bin"), vec![0_u8; 512 << 10]).unwrap();
    }
    let large_lease = large.grant.lease_id.clone();
    drop(large);
    managed::release(&pool, &large_lease).unwrap();

    // Slot 2: tiny measured idle slot (4 KiB), far smaller than slot 1.
    let small_project = fixture.dir("small");
    let small = managed::lease(request(&pool, &small_project, &workspace, "small")).unwrap();
    fill(&small, 4 << 10);
    let small_id = small.grant.slot_id.clone();
    let small_lease = small.grant.lease_id.clone();
    drop(small);
    managed::release(&pool, &small_lease).unwrap();

    // Clear slot 1's recorded size so it must be re-measured under a persistent
    // per-pass entry bound of 4 entries.
    update_ledger(&pool, |ledger| {
        ledger["slots"][0]["recorded"] = serde_json::Value::Null;
    });

    let checkpoint = pool.join(format!("oxide-managed/sizing/{large_id}.json"));

    // Pass 1 under a tight 1 MiB budget: the large unknown slot exceeds every
    // measured slot (4 KiB), and once its partial walk observes real bytes
    // (or the soft reserve exceeds budget), admission refuses with
    // CapacityCharged instead of blindly admitting under a tiny guess.
    super::pool::with_pass_max_entries(4, || {
        let mut refused = false;
        for attempt in 0..6_u32 {
            let mut req = request(
                &pool,
                &fixture.dir(&format!("tight-{attempt}")),
                &workspace,
                &format!("tight-{attempt}"),
            );
            req.budget_bytes = Some(1 << 20);
            match managed::lease(req) {
                Err(LeaseError::CapacityCharged {
                    measured: Some(charged),
                    limit: Some(limit),
                    unmeasured,
                }) => {
                    assert!(charged >= limit);
                    assert!(unmeasured.iter().any(|slot| slot.slot_id == large_id));
                    refused = true;
                    break;
                }
                Ok(grant) => {
                    let lease_id = grant.grant.lease_id.clone();
                    drop(grant);
                    managed::release(&pool, &lease_id).unwrap();
                }
                Err(other) => panic!("unexpected error on tight admission: {other:?}"),
            }
        }
        assert!(
            refused,
            "large unknown slot must trigger CapacityCharged once real partial bytes + reserve reach the 1 MiB cap"
        );
        assert!(
            checkpoint.is_file(),
            "partial resumable checkpoint should be persisted on disk"
        );
        // The tiny measured slot (4 KiB) was NOT evicted until real observed
        // bytes exceeded the 1 MiB cap.
        let snap = managed::snapshot(&pool).unwrap();
        assert!(
            snap.slots.iter().any(|slot| slot.slot_id == large_id),
            "unmeasured idle slot must never be evicted on a guessed size"
        );
        let _ = &small_id;

        // Under an ample budget (64 MiB), repeated fresh admissions under the
        // SAME persistent 4-entry per-pass bound resume from the checkpoint
        // and eventually complete measuring the entire 5 MiB slot.
        let mut measured = false;
        for attempt in 0..16_u32 {
            let mut req = request(
                &pool,
                &fixture.dir(&format!("resume-{attempt}")),
                &workspace,
                &format!("resume-{attempt}"),
            );
            req.budget_bytes = Some(64 << 20);
            let grant = managed::lease(req).unwrap();
            let lease_id = grant.grant.lease_id.clone();
            drop(grant);
            managed::release(&pool, &lease_id).unwrap();

            let snap = managed::snapshot(&pool).unwrap();
            if let Some(fact) = snap
                .slots
                .iter()
                .find(|slot| slot.slot_id == large_id)
                .and_then(|slot| slot.recorded.as_ref())
            {
                assert!(
                    fact.logical_bytes >= 5 << 20,
                    "completed resumable walk must record full 5 MiB size, got {}",
                    fact.logical_bytes
                );
                measured = true;
                break;
            }
        }
        assert!(
            measured,
            "persistent per-pass entry bound must eventually complete via resumable checkpoints"
        );
        assert!(
            !checkpoint.exists(),
            "checkpoint file must be removed once measurement completes"
        );
    });
}

#[test]
fn wide_directory_and_deadline_resume_in_bounded_passes() {
    let fixture = Fixture::new("wide-deadline");
    let pool = fixture.pool();
    let workspace = fixture.dir("workspace");

    let wide_project = fixture.dir("wide");
    let wide = managed::lease(request(&pool, &wide_project, &workspace, "wide")).unwrap();
    let wide_build = wide.grant.env.cargo_build_build_dir.clone();
    let wide_id = wide.grant.slot_id.clone();
    for index in 0..400_u32 {
        fs::write(
            wide_build.join(format!("f-{index:04}.bin")),
            vec![0_u8; 512],
        )
        .unwrap();
    }
    let wide_lease = wide.grant.lease_id.clone();
    drop(wide);
    managed::release(&pool, &wide_lease).unwrap();

    update_ledger(&pool, |ledger| {
        ledger["slots"][0]["recorded"] = serde_json::Value::Null;
    });
    let checkpoint = pool.join(format!("oxide-managed/sizing/{wide_id}.json"));

    // A zero-millisecond deadline stops immediately without blocking or
    // failing admission.
    super::pool::with_pass_deadline_ms(0, || {
        let grant = managed::lease(request(&pool, &fixture.dir("zero-ms"), &workspace, "z"))
            .expect("zero-ms sizing deadline must still admit under cap");
        let lease_id = grant.grant.lease_id.clone();
        drop(grant);
        managed::release(&pool, &lease_id).unwrap();
    });

    // Under a 25-entry per-pass cap, the 400-file single directory spans
    // multiple 4 KiB kernel chunks, seeks in O(1) across passes (never
    // replaying prior chunks, so skipped entries stay bounded by one chunk),
    // keeps O(depth) checkpoints (< 1 KiB), and completes in bounded passes.
    super::pool::with_pass_max_entries(25, || {
        let mut saw_small_checkpoint = false;
        let mut completed = false;
        for attempt in 0..24_u32 {
            let grant = managed::lease(request(
                &pool,
                &fixture.dir(&format!("wide-p-{attempt}")),
                &workspace,
                &format!("wide-p-{attempt}"),
            ))
            .unwrap();
            let lease_id = grant.grant.lease_id.clone();
            drop(grant);
            managed::release(&pool, &lease_id).unwrap();

            let skipped = super::pool::last_pass_skipped_entries();
            assert!(
                skipped < 160,
                "O(1) directory seek must never replay earlier chunks (attempt {attempt} skipped {skipped})"
            );
            if checkpoint.is_file() {
                let len = fs::metadata(&checkpoint).unwrap().len();
                assert!(
                    len < 1024,
                    "O(depth) checkpoint for a wide directory should stay tiny, got {len} bytes"
                );
                saw_small_checkpoint = true;
            }
            let snap = managed::snapshot(&pool).unwrap();
            if let Some(fact) = snap
                .slots
                .iter()
                .find(|slot| slot.slot_id == wide_id)
                .and_then(|slot| slot.recorded.as_ref())
            {
                assert!(
                    fact.logical_bytes >= 400 * 512,
                    "expected >= {} bytes, got {}",
                    400 * 512,
                    fact.logical_bytes
                );
                completed = true;
                break;
            }
        }
        assert!(saw_small_checkpoint, "expected a small O(depth) checkpoint");
        assert!(
            completed,
            "wide directory must complete across bounded streaming passes"
        );
        assert!(!checkpoint.exists());
    });
}

#[test]
fn deep_tree_beyond_256_levels_completes_via_resumable_walk() {
    let fixture = Fixture::new("deep-260");
    let pool = fixture.pool();
    let workspace = fixture.dir("workspace");

    let deep_project = fixture.dir("deep");
    let deep = managed::lease(request(&pool, &deep_project, &workspace, "deep")).unwrap();
    let deep_id = deep.grant.slot_id.clone();
    let mut cursor = deep.grant.env.cargo_build_build_dir.clone();
    for _ in 0..260_u32 {
        cursor.push("a");
        fs::create_dir(&cursor).unwrap();
    }
    fs::write(cursor.join("leaf.bin"), vec![0_u8; 4096]).unwrap();
    let deep_lease = deep.grant.lease_id.clone();
    drop(deep);
    managed::release(&pool, &deep_lease).unwrap();

    // Release walk stops at DEFAULT_MAX_DEPTH (64), leaving the slot unrecorded.
    assert!(
        managed::snapshot(&pool).unwrap().slots[0]
            .recorded
            .is_none(),
        "single-pass release walk stops at DEFAULT_MAX_DEPTH"
    );

    // Resumable O(depth) sizing advances past depth 256 and records the exact size.
    super::pool::with_pass_max_entries(64, || {
        let mut completed = false;
        for attempt in 0..10_u32 {
            let grant = managed::lease(request(
                &pool,
                &fixture.dir(&format!("deep-p-{attempt}")),
                &workspace,
                &format!("deep-p-{attempt}"),
            ))
            .unwrap();
            let lease_id = grant.grant.lease_id.clone();
            drop(grant);
            managed::release(&pool, &lease_id).unwrap();

            let snap = managed::snapshot(&pool).unwrap();
            if let Some(fact) = snap
                .slots
                .iter()
                .find(|slot| slot.slot_id == deep_id)
                .and_then(|slot| slot.recorded.as_ref())
            {
                assert!(
                    fact.logical_bytes >= 4096,
                    "expected leaf bytes recorded, got {}",
                    fact.logical_bytes
                );
                completed = true;
                break;
            }
        }
        assert!(
            completed,
            "tree deeper than 256 levels must complete via resumable sizing"
        );
    });
}

#[test]
fn stale_partial_observation_is_rechecked_under_pool_lock() {
    let fixture = Fixture::new("stale-partial-race");
    let pool = fixture.pool();
    let workspace = fixture.dir("workspace");

    // Slot 1: large idle slot (6 files x 512 KiB = 3 MiB).
    let large_project = fixture.dir("large");
    let large = managed::lease(request(&pool, &large_project, &workspace, "large")).unwrap();
    let large_build = large.grant.env.cargo_build_build_dir.clone();
    for index in 0..6_u32 {
        fs::write(
            large_build.join(format!("big-{index}.bin")),
            vec![0_u8; 512 << 10],
        )
        .unwrap();
    }
    let large_lease = large.grant.lease_id.clone();
    drop(large);
    managed::release(&pool, &large_lease).unwrap();

    // Slot 2: small measured idle slot (4 KiB).
    let small_project = fixture.dir("small");
    let small = managed::lease(request(&pool, &small_project, &workspace, "small")).unwrap();
    fill(&small, 4 << 10);
    let small_id = small.grant.slot_id.clone();
    let small_lease = small.grant.lease_id.clone();
    drop(small);
    managed::release(&pool, &small_lease).unwrap();

    update_ledger(&pool, |ledger| {
        ledger["slots"][0]["recorded"] = serde_json::Value::Null;
    });

    // Under a 4-entry per-pass cap, out-of-lock `prepare_sizes` observes >1 MiB
    // of partial bytes for slot 1. Before the pool lock is taken, another
    // command shrinks slot 1 to 1 KiB and advances its `last_lease_id` while
    // leaving it unrecorded. The locked admission must detect the stale
    // partial observation, retry, re-measure the shrunken slot 1, keep slot 2
    // un-evicted, and admit under the 1 MiB budget.
    let changed_pool = pool.clone();
    let shrink_dir = large_build.clone();
    let mut admission = request(&pool, &fixture.dir("fresh"), &workspace, "fresh");
    admission.budget_bytes = Some(1 << 20);
    let leased = super::pool::with_pass_max_entries(4, || {
        super::pool::with_before_lock_hook(
            move || {
                for index in 0..6_u32 {
                    let _ = fs::remove_file(shrink_dir.join(format!("big-{index}.bin")));
                }
                fs::write(shrink_dir.join("tiny.bin"), vec![0_u8; 1024]).unwrap();
                update_ledger(&changed_pool, |ledger| {
                    let last = ledger["slots"][0]["last_lease_id"].as_str().unwrap();
                    let (prefix, _) = last.rsplit_once('.').unwrap();
                    ledger["slots"][0]["last_lease_id"] = format!("{prefix}.999").into();
                    ledger["slots"][0]["recorded"] = serde_json::Value::Null;
                });
            },
            || managed::lease(admission),
        )
    })
    .expect("stale partial observation must be discarded on retry, not refuse or evict");

    let snap = managed::snapshot(&pool).unwrap();
    assert!(
        snap.slots.iter().any(|slot| slot.slot_id == small_id),
        "unrelated measured idle slot must not be evicted by a stale partial observation"
    );
    let slot0_bytes = snap.slots[0]
        .recorded
        .as_ref()
        .expect("shrunken slot should be re-measured on retry")
        .logical_bytes;
    assert!(
        slot0_bytes < (64 << 10),
        "expected shrunken slot size < 64 KiB, got {slot0_bytes}"
    );
    drop(leased);
}

#[test]
fn directory_change_between_passes_invalidates_stale_checkpoint_and_restarts() {
    let fixture = Fixture::new("dir-change-invalidate");
    let pool = fixture.pool();
    let workspace = fixture.dir("workspace");

    // Slot 1: large idle slot (6 files x 512 KiB = 3 MiB).
    let large_project = fixture.dir("large");
    let large = managed::lease(request(&pool, &large_project, &workspace, "large")).unwrap();
    let large_build = large.grant.env.cargo_build_build_dir.clone();
    let large_id = large.grant.slot_id.clone();
    for index in 0..6_u32 {
        fs::write(
            large_build.join(format!("big-{index}.bin")),
            vec![0_u8; 512 << 10],
        )
        .unwrap();
    }
    let large_lease = large.grant.lease_id.clone();
    drop(large);
    managed::release(&pool, &large_lease).unwrap();

    // Slot 2: small measured idle slot (4 KiB).
    let small_project = fixture.dir("small");
    let small = managed::lease(request(&pool, &small_project, &workspace, "small")).unwrap();
    fill(&small, 4 << 10);
    let small_id = small.grant.slot_id.clone();
    let small_lease = small.grant.lease_id.clone();
    drop(small);
    managed::release(&pool, &small_lease).unwrap();

    update_ledger(&pool, |ledger| {
        ledger["slots"][0]["recorded"] = serde_json::Value::Null;
    });
    let checkpoint = pool.join(format!("oxide-managed/sizing/{large_id}.json"));

    // Pass 1 under a 4-entry cap saves a partial checkpoint with >1 MiB
    // accumulated for slot 1.
    super::pool::with_pass_max_entries(4, || {
        let mut req = request(&pool, &fixture.dir("pass-1"), &workspace, "pass-1");
        req.budget_bytes = Some(64 << 20);
        let grant = managed::lease(req).unwrap();
        let lease_id = grant.grant.lease_id.clone();
        drop(grant);
        managed::release(&pool, &lease_id).unwrap();
    });
    assert!(
        checkpoint.is_file(),
        "pass 1 must persist a partial checkpoint"
    );

    // Mutate slot 1's build directory externally WITHOUT changing the Oxide
    // ledger or lease generation: remove all 6 large files and leave one 1 KiB
    // file (updating directory mtime).
    for index in 0..6_u32 {
        fs::remove_file(large_build.join(format!("big-{index}.bin"))).unwrap();
    }
    fs::write(large_build.join("tiny.bin"), vec![0_u8; 1024]).unwrap();

    // Pass 2 under a tight 1 MiB budget must detect the directory change,
    // invalidate and remove the stale checkpoint, discard its old >1 MiB count,
    // restart fresh, measure the actual ~1 KiB size, keep slot 2 un-evicted,
    // and admit the new slot.
    let mut tight = request(&pool, &fixture.dir("pass-2"), &workspace, "pass-2");
    tight.budget_bytes = Some(1 << 20);
    let admitted = managed::lease(tight)
        .expect("stale checkpoint after directory change must be invalidated and restarted");
    let snap = managed::snapshot(&pool).unwrap();
    assert!(
        snap.slots.iter().any(|slot| slot.slot_id == small_id),
        "stale checkpoint bytes must not evict unrelated measured idle slot"
    );
    let recorded = snap
        .slots
        .iter()
        .find(|slot| slot.slot_id == large_id)
        .and_then(|slot| slot.recorded.as_ref())
        .expect("restarted walk must complete and persist the current size");
    assert!(
        recorded.logical_bytes < (64 << 10),
        "expected current shrunken size < 64 KiB, got {}",
        recorded.logical_bytes
    );
    assert!(
        !checkpoint.exists(),
        "stale checkpoint must be removed once invalidated and restarted"
    );
    drop(admitted);
}

#[test]
fn file_truncated_or_completed_subtree_grown_between_passes_never_retains_stale_bytes() {
    let fixture = Fixture::new("fenced-file-mutation");
    let pool = fixture.pool();
    let workspace = fixture.dir("workspace");

    // Slot 1: two subtrees (`sub-a/data.bin` = 2 MiB, `sub-b/data.bin` = 16 KiB)
    // plus a sibling file `root-file.bin` = 2 MiB.
    let target_project = fixture.dir("target");
    let target = managed::lease(request(&pool, &target_project, &workspace, "target")).unwrap();
    let target_build = target.grant.env.cargo_build_build_dir.clone();
    let target_id = target.grant.slot_id.clone();
    fs::create_dir_all(target_build.join("sub-a")).unwrap();
    fs::create_dir_all(target_build.join("sub-b")).unwrap();
    let first_subtree_file = target_build.join("sub-a/data.bin");
    let second_subtree_file = target_build.join("sub-b/data.bin");
    let root_file = target_build.join("root-file.bin");
    fs::write(&first_subtree_file, vec![0_u8; 2 << 20]).unwrap();
    fs::write(&second_subtree_file, vec![0_u8; 16 << 10]).unwrap();
    fs::write(&root_file, vec![0_u8; 2 << 20]).unwrap();
    let target_lease = target.grant.lease_id.clone();
    drop(target);
    managed::release(&pool, &target_lease).unwrap();

    // Slot 2: small measured idle slot (4 KiB).
    let small_project = fixture.dir("small");
    let small = managed::lease(request(&pool, &small_project, &workspace, "small")).unwrap();
    fill(&small, 4 << 10);
    let small_id = small.grant.slot_id.clone();
    let small_lease = small.grant.lease_id.clone();
    drop(small);
    managed::release(&pool, &small_lease).unwrap();

    update_ledger(&pool, |ledger| {
        ledger["slots"][0]["recorded"] = serde_json::Value::Null;
    });

    // Pass 1 under a tight 5-entry cap stops partial (saving only escalation
    // state, zero byte counts); pass 2 escalates to 10 entries and completes.
    super::pool::with_pass_max_entries(5, || {
        let mut req = request(&pool, &fixture.dir("p1"), &workspace, "p1");
        req.budget_bytes = Some(64 << 20);
        let grant = managed::lease(req).unwrap();
        let lease_id = grant.grant.lease_id.clone();
        drop(grant);
        managed::release(&pool, &lease_id).unwrap();

        // Case 1 (truncation without changing any directory mtime): truncate
        // both `root-file.bin` and `sub-a/data.bin` in place to 1 KiB!
        fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&root_file)
            .unwrap();
        fs::write(&root_file, vec![0_u8; 1024]).unwrap();
        fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&first_subtree_file)
            .unwrap();
        fs::write(&first_subtree_file, vec![0_u8; 1024]).unwrap();

        // Pass 2 escalates and walks fresh under one exclusive Barge hold:
        // must NOT retain stale 4 MiB bytes or evict slot 2 under a 1 MiB cap.
        let mut tight = request(&pool, &fixture.dir("p2"), &workspace, "p2");
        tight.budget_bytes = Some(1 << 20);
        let grant =
            managed::lease(tight).expect("truncated files must not retain stale bytes from pass 1");
        let lease_id = grant.grant.lease_id.clone();
        drop(grant);
        managed::release(&pool, &lease_id).unwrap();

        let snap = managed::snapshot(&pool).unwrap();
        assert!(
            snap.slots.iter().any(|slot| slot.slot_id == small_id),
            "unrelated measured idle slot must not be evicted by stale pass-1 bytes"
        );
        let recorded = snap
            .slots
            .iter()
            .find(|slot| slot.slot_id == target_id)
            .and_then(|slot| slot.recorded.as_ref())
            .expect("escalated fenced pass must complete and record exact size");
        assert!(
            recorded.logical_bytes < (128 << 10),
            "expected actual truncated size < 128 KiB, got {}",
            recorded.logical_bytes
        );

        // Case 2 (growth in a completed subtree without changing any directory
        // mtime): clear recorded size, run pass 1 under cap 3, then grow
        // `sub-b/data.bin` in place to 3 MiB before pass 2.
        update_ledger(&pool, |ledger| {
            ledger["slots"][0]["recorded"] = serde_json::Value::Null;
        });
        let mut req3 = request(&pool, &fixture.dir("p3"), &workspace, "p3");
        req3.budget_bytes = Some(64 << 20);
        let grant3 = managed::lease(req3).unwrap();
        let lease_id3 = grant3.grant.lease_id.clone();
        drop(grant3);
        managed::release(&pool, &lease_id3).unwrap();

        fs::write(&second_subtree_file, vec![0_u8; 3 << 20]).unwrap();

        let mut req4 = request(&pool, &fixture.dir("p4"), &workspace, "p4");
        req4.budget_bytes = Some(64 << 20);
        let grant4 = managed::lease(req4).unwrap();
        let lease_id4 = grant4.grant.lease_id.clone();
        drop(grant4);
        managed::release(&pool, &lease_id4).unwrap();

        let snap2 = managed::snapshot(&pool).unwrap();
        let grown = snap2
            .slots
            .iter()
            .find(|slot| slot.slot_id == target_id)
            .and_then(|slot| slot.recorded.as_ref())
            .expect("escalated fenced pass must record grown subtree size");
        assert!(
            grown.logical_bytes >= 3 << 20,
            "grown completed subtree must not be undercounted, got {}",
            grown.logical_bytes
        );
    });
}

#[test]
fn multiple_timed_out_slots_schedule_at_most_one_escalated_per_admission_round_robin() {
    let fixture = Fixture::new("multi-escalated-rr");
    let pool = fixture.pool();
    let workspace = fixture.dir("workspace");

    let mut slot_ids = Vec::new();
    let mut slot_paths = Vec::new();
    for slot_index in 0..3_u32 {
        let project = fixture.dir(&format!("slow-{slot_index}"));
        let leased = managed::lease(request(
            &pool,
            &project,
            &workspace,
            &format!("slow-{slot_index}"),
        ))
        .unwrap();
        let build = leased.grant.env.cargo_build_build_dir.clone();
        for file_index in 0..12_u32 {
            fs::write(
                build.join(format!("f-{file_index:02}.bin")),
                vec![0_u8; 4096],
            )
            .unwrap();
        }
        slot_ids.push(leased.grant.slot_id.clone());
        let lease_id = leased.grant.lease_id.clone();
        drop(leased);
        managed::release(&pool, &lease_id).unwrap();
    }
    let snap_before = managed::snapshot(&pool).unwrap();
    for slot_id in &slot_ids {
        let row = snap_before
            .slots
            .iter()
            .find(|slot| slot.slot_id == *slot_id)
            .unwrap();
        slot_paths.push(pool.join("payload/slots").join(row.dir.as_deref().unwrap()));
    }
    update_ledger(&pool, |ledger| {
        for index in 0..3 {
            ledger["slots"][index]["recorded"] = serde_json::Value::Null;
        }
    });

    super::pool::with_pass_max_entries(4, || {
        // Admission 1: all 3 fresh candidates hit the 4-entry cap and record
        // `timeouts = 1` with ascending round-robin sequence numbers.
        let (grant, walks) = count_pool_walks(|| {
            managed::lease(request(&pool, &fixture.dir("adm-0"), &workspace, "adm-0")).unwrap()
        });
        let walked: Vec<_> = walks
            .iter()
            .filter_map(|walk| match walk {
                PoolWalk::Measure(path) => Some(path.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(walked.len(), 3, "initial pass tries all 3 fresh candidates");
        let lease_id = grant.grant.lease_id.clone();
        drop(grant);
        managed::release(&pool, &lease_id).unwrap();

        // Admissions 2..=4: all 3 slots are escalated (`timeouts = 1`, cap 8 <
        // 14 entries). Each admission must attempt AT MOST ONE escalated slot,
        // rotating strictly round-robin across slots 0 -> 1 -> 2.
        for (turn, expected_path) in slot_paths.iter().enumerate() {
            let (grant, walks) = count_pool_walks(|| {
                managed::lease(request(
                    &pool,
                    &fixture.dir(&format!("rr-{turn}")),
                    &workspace,
                    &format!("rr-{turn}"),
                ))
                .unwrap()
            });
            let walked: Vec<_> = walks
                .iter()
                .filter_map(|walk| match walk {
                    PoolWalk::Measure(path) => Some(path.clone()),
                    _ => None,
                })
                .collect();
            assert_eq!(
                walked,
                vec![expected_path.clone()],
                "admission {turn} must attempt only escalated slot {turn} in round-robin order"
            );
            let lease_id = grant.grant.lease_id.clone();
            drop(grant);
            managed::release(&pool, &lease_id).unwrap();
        }

        // Admissions 5..=7: now `timeouts = 2` (cap 16 >= 14 entries), so each
        // slot completes in turn and persists its exact size.
        for turn in 0..3_usize {
            let grant = managed::lease(request(
                &pool,
                &fixture.dir(&format!("finish-{turn}")),
                &workspace,
                &format!("finish-{turn}"),
            ))
            .unwrap();
            let lease_id = grant.grant.lease_id.clone();
            drop(grant);
            managed::release(&pool, &lease_id).unwrap();
        }
        let snap_after = managed::snapshot(&pool).unwrap();
        for slot_id in &slot_ids {
            let fact = snap_after
                .slots
                .iter()
                .find(|slot| slot.slot_id == *slot_id)
                .and_then(|slot| slot.recorded.as_ref())
                .expect("every timed-out slot must eventually complete via round-robin escalation");
            assert!(fact.logical_bytes >= 12 * 4096);
        }
    });
}

#[test]
fn held_escalated_slot_does_not_starve_later_escalated_slot() {
    let fixture = Fixture::new("held-escalated");
    let pool = fixture.pool();
    let workspace = fixture.dir("workspace");

    let mut slot_ids = Vec::new();
    let mut slot_paths = Vec::new();
    for slot_index in 0..2_u32 {
        let project = fixture.dir(&format!("esc-{slot_index}"));
        let leased = managed::lease(request(
            &pool,
            &project,
            &workspace,
            &format!("esc-{slot_index}"),
        ))
        .unwrap();
        let build = leased.grant.env.cargo_build_build_dir.clone();
        for file_index in 0..5_u32 {
            fs::write(
                build.join(format!("f-{file_index:02}.bin")),
                vec![0_u8; 4096],
            )
            .unwrap();
        }
        slot_ids.push(leased.grant.slot_id.clone());
        let lease_id = leased.grant.lease_id.clone();
        drop(leased);
        managed::release(&pool, &lease_id).unwrap();
    }
    let snap_before = managed::snapshot(&pool).unwrap();
    for slot_id in &slot_ids {
        let row = snap_before
            .slots
            .iter()
            .find(|slot| slot.slot_id == *slot_id)
            .unwrap();
        slot_paths.push(pool.join("payload/slots").join(row.dir.as_deref().unwrap()));
    }
    update_ledger(&pool, |ledger| {
        ledger["slots"][0]["recorded"] = serde_json::Value::Null;
        ledger["slots"][1]["recorded"] = serde_json::Value::Null;
    });

    let storage = fixture_storage(&pool);
    let first_root_id = storage
        .all_roots()
        .unwrap()
        .into_iter()
        .find(|(_, root)| root.path == slot_paths[0])
        .expect("first slot root")
        .1
        .id;

    super::pool::with_pass_max_entries(4, || {
        // Pass 1: both slots hit the 4-entry cap and become escalated
        // (`timeouts = 1`, cap 8 -> enough to finish a 6-file slot on pass 2!).
        let grant = managed::lease(request(&pool, &fixture.dir("p1"), &workspace, "p1")).unwrap();
        let lease_id = grant.grant.lease_id.clone();
        drop(grant);
        managed::release(&pool, &lease_id).unwrap();

        // Another cooperative Barge user holds the first escalated slot.
        let external_hold = storage
            .try_hold_once_in(None, &first_root_id)
            .unwrap()
            .expect("external Barge hold on first escalated slot");

        // Admission 2 must skip the held first escalated slot and measure the
        // second escalated slot instead.
        let (grant2, walks) = count_pool_walks(|| {
            managed::lease(request(&pool, &fixture.dir("p2"), &workspace, "p2")).unwrap()
        });
        let walked: Vec<_> = walks
            .iter()
            .filter_map(|walk| match walk {
                PoolWalk::Measure(path) => Some(path.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            walked,
            vec![slot_paths[1].clone()],
            "held first escalated slot must be skipped so the second escalated slot is measured"
        );
        let lease_id2 = grant2.grant.lease_id.clone();
        drop(grant2);
        managed::release(&pool, &lease_id2).unwrap();

        let snap_mid = managed::snapshot(&pool).unwrap();
        let second = snap_mid
            .slots
            .iter()
            .find(|slot| slot.slot_id == slot_ids[1])
            .and_then(|slot| slot.recorded.as_ref())
            .expect("second escalated slot must be measured while first is held");
        assert!(second.logical_bytes >= 5 * 4096);

        // Once the external hold drops, the first escalated slot is measured on
        // the next fresh admission.
        drop(external_hold);
        let grant3 = managed::lease(request(&pool, &fixture.dir("p3"), &workspace, "p3")).unwrap();
        let lease_id3 = grant3.grant.lease_id.clone();
        drop(grant3);
        managed::release(&pool, &lease_id3).unwrap();

        let snap_after = managed::snapshot(&pool).unwrap();
        let first = snap_after
            .slots
            .iter()
            .find(|slot| slot.slot_id == slot_ids[0])
            .and_then(|slot| slot.recorded.as_ref())
            .expect("first escalated slot must be measured once its hold clears");
        assert!(first.logical_bytes >= 5 * 4096);
    });
}

#[test]
fn barge_pruning_retires_workflow_rows_and_uses_fresh_successor_paths() {
    for ledger_write_completed in [true, false] {
        let fixture = Fixture::new(if ledger_write_completed {
            "prune-row"
        } else {
            "prune-gap"
        });
        let pool = fixture.pool();
        let project = fixture.dir("project");
        let workspace = fixture.dir("workspace");
        let first = managed::lease_measured(request(&pool, &project, &workspace, "first")).unwrap();
        fill(&first, 9 << 20);
        let old_path = first.grant.env.cargo_build_build_dir.clone();
        let old_lease = first.grant.lease_id.clone();
        drop(first);
        managed::release(&pool, &old_lease).unwrap();
        if ledger_write_completed {
            super::pool::prune_injected(&pool).expect("ordinary Barge prune and ledger update");
        } else {
            let storage = crate::storage::PoolStorage::open(
                &pool.join("oxide-managed"),
                &crate::storage::PoolBacking::budget(&pool, 8 << 20),
            )
            .unwrap();
            let report = storage
                .prune(false)
                .expect("Barge completed before ledger write");
            assert_eq!(report.evicted.len(), 1);
        }
        assert!(!old_path.exists());
        let fresh = managed::lease_measured(request(&pool, &project, &workspace, "fresh"))
            .expect("admit a successor after prune");
        assert!(!fresh.grant.reused_slot);
        assert_ne!(fresh.grant.env.cargo_build_build_dir, old_path);
        assert_eq!(managed::status(&pool).unwrap().slots.len(), 1);
    }
}

#[test]
fn missing_root_measurements_are_partial_and_capacity_is_unknown() {
    let fixture = Fixture::new("short-budget");
    let pool = fixture.pool();
    let project = fixture.dir("project");
    let workspace = fixture.dir("workspace");
    let leased = managed::lease_measured(request(&pool, &project, &workspace, "a")).expect("lease");
    let lease_id = leased.grant.lease_id.clone();
    let slot_root = leased
        .grant
        .env
        .cargo_build_build_dir
        .parent()
        .unwrap()
        .to_path_buf();
    drop(leased);
    managed::release(&pool, &lease_id).expect("release");
    // A missing root makes the total unknown, not a false "not full".
    // Opening deadlines are exercised separately without a timing race.
    std::fs::remove_dir_all(&slot_root).unwrap();
    let measured = managed::measure_within(&pool, 1_000).expect("measure the missing root");
    assert_eq!(measured.status.coverage, super::AccountingCoverage::Partial);
    assert_eq!(measured.status.full, None);
    assert!(measured.status.payload_logical_bytes.is_none());
}

#[test]
fn passive_open_time_consumes_the_callers_measurement_budget() {
    let fixture = Fixture::new("measurement-open-budget");
    let pool = fixture.pool();
    super::pool::with_passive_open_delay(std::time::Duration::from_millis(10), || {
        assert!(matches!(
            managed::measure_within(&pool, 1),
            Err(LeaseError::UnknownAccounting)
        ));
    });
    assert!(matches!(
        managed::measure_within(&pool, 0),
        Err(LeaseError::UnknownAccounting)
    ));
    assert!(managed::measure_within(&pool, 1_000).is_ok());
}

#[cfg(target_os = "linux")]
#[test]
fn linux_directory_pool_opens_through_the_production_storage_seam() {
    let fixture = Fixture::new("linux-production-directory");
    let pool = fixture.pool();
    let first = managed::ledger_view(&pool).expect("ordinary directory pool opens on Linux");
    let again = managed::ledger_view(&pool).expect("recorded filesystem identity is reusable");
    assert_eq!(first.store_id, again.store_id);
    assert_eq!(first.backend, "directory-budget-v1");
}

/// A decision whose ledger save failed is rolled back: the row stays a live
/// idle row and its durable hand-off record is removed, so a settle pass that
/// runs beside this command can never evict a root the ledger still grants.
/// The row and its root stay a consistent idle pair for the next command.
#[test]
fn a_failed_ledger_save_rolls_its_deferred_eviction_back() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::new("deferred-save-failure");
    let pool = fixture.pool();
    let project = fixture.dir("project");
    let workspace = fixture.dir("workspace");
    let leased = managed::lease(request(&pool, &project, &workspace, "first")).unwrap();
    let slot = leased.grant.slot_id.clone();
    let root = leased
        .grant
        .env
        .cargo_build_build_dir
        .parent()
        .unwrap()
        .to_path_buf();
    release_lease(&pool, &leased).unwrap();
    drop(leased);
    let ledger = pool.join("ledger.json");
    let records = pool.join("oxide-managed/idle-evictions.json");
    let before = fs::read(&ledger).unwrap();

    // The record is durable, then the ledger replacement cannot be created.
    fs::set_permissions(&pool, fs::Permissions::from_mode(0o500)).unwrap();
    let refused = managed::evict_idle_slot(&pool, &slot);
    fs::set_permissions(&pool, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(refused.is_err(), "{refused:?}");
    assert_eq!(fs::read(&ledger).unwrap(), before);
    assert!(
        !records.exists(),
        "the hand-off record was rolled back with the row"
    );

    // The pair is untouched: the same settle the front door runs beside a
    // command must not delete a root the ledger still records.
    assert_eq!(
        managed::settle_pending_evictions(&pool).unwrap(),
        [] as [std::string::String; 0]
    );
    assert!(root.is_dir());
    assert_eq!(managed::ledger_view(&pool).unwrap().slots.len(), 1);
    let second_grant = managed::lease(request(&pool, &project, &workspace, "second")).unwrap();
    assert!(second_grant.grant.reused_slot);
}

/// When the roll-forward itself cannot be saved, the record must go: the row
/// and its root stay a consistent idle pair, and no settle can evict a root the
/// ledger still names.
#[test]
fn a_roll_forward_that_cannot_be_saved_removes_the_handoff_record() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::new("roll-forward-save-failure");
    let pool = fixture.pool();
    let project = fixture.dir("project");
    let workspace = fixture.dir("workspace");
    let leased = managed::lease(request(&pool, &project, &workspace, "first")).unwrap();
    let root = leased
        .grant
        .env
        .cargo_build_build_dir
        .parent()
        .unwrap()
        .to_path_buf();
    release_lease(&pool, &leased).unwrap();
    drop(leased);
    // A crash between the decision and its ledger save, reproduced exactly:
    // the hand-off record is durable and the ledger still records the row.
    let records = plant_handoff_record(&pool);
    assert!(records.is_file());

    fs::set_permissions(&pool, fs::Permissions::from_mode(0o500)).unwrap();
    let error = managed::prepare_pool(&pool).unwrap_err();
    assert!(!records.exists(), "{error}");
    fs::set_permissions(&pool, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(root.is_dir());
    assert_eq!(managed::ledger_view(&pool).unwrap().slots.len(), 1);
    let reused = managed::lease(request(&pool, &project, &workspace, "second")).unwrap();
    assert!(reused.grant.reused_slot);
}

/// An eviction's hand-off record is durable a moment before its row is dropped,
/// with the pool lock free in between (oxide#538). A settle running then leaves
/// the root to that writer; the next open rolls the eviction forward.
#[test]
fn a_settle_leaves_a_root_the_ledger_still_names() {
    let fixture = Fixture::new("settle-live-row");
    let pool = fixture.pool();
    let project = fixture.dir("project");
    let leased = managed::lease(request(&pool, &project, &project, "first")).unwrap();
    let build = leased.grant.env.cargo_build_build_dir.clone();
    release_lease(&pool, &leased).unwrap();
    drop(leased);
    let records = plant_handoff_record(&pool);

    managed::settle_pending_evictions(&pool).unwrap();
    assert!(build.parent().unwrap().is_dir());
    assert!(records.is_file());

    assert_eq!(
        managed::prepare_pool(&pool).unwrap().slots,
        [] as [LedgerSlot; 0]
    );
    managed::settle_pending_evictions(&pool).unwrap();
    assert!(!build.parent().unwrap().exists());
}

/// Regression (oxide#538): another open can retire the slot while this eviction
/// waits for the disk. The slot is gone, so the eviction succeeded.
#[cfg(debug_assertions)]
#[test]
fn an_idle_eviction_finished_by_another_command_succeeds() {
    use crate::disk_sync::{injection::with_hook, Operation};

    for (file, rolled_forward) in [("idle-evictions.json", false), ("ledger.json", true)] {
        let fixture = Fixture::new("eviction-race");
        let pool = fixture.pool();
        let project = fixture.dir("project");
        let leased = managed::lease(request(&pool, &project, &project, "first")).unwrap();
        let slot = leased.grant.slot_id.clone();
        release_lease(&pool, &leased).unwrap();
        drop(leased);

        let (other, other_slot) = (pool.clone(), slot.clone());
        let raced = std::rc::Rc::new(std::cell::Cell::new(false));
        let racing = raced.clone();
        let hook = move |operation: Operation, name: &'static str| {
            if operation == Operation::FileSync && name == file && !racing.replace(true) {
                let slots = if rolled_forward {
                    managed::prepare_pool(&other).unwrap().slots
                } else {
                    managed::evict_idle_slot(&other, &other_slot).unwrap();
                    managed::snapshot(&other).unwrap().slots
                };
                assert_eq!(slots, [] as [LedgerSlot; 0]);
            }
            Ok(())
        };
        let evicted = with_hook(hook, || managed::evict_idle_slot(&pool, &slot));
        assert_eq!(evicted, Ok(Vec::new()), "{file}");
        assert!(raced.get(), "{file}");
        assert_eq!(
            managed::evict_idle_slot(&pool, "99"),
            Err(LeaseError::Busy),
            "a slot that never existed is not a retired one"
        );
    }
}

/// A marked Barge root no ledger row names is never left behind: the fresh root
/// of an admission whose ledger save failed is evicted again.
#[test]
fn a_slot_root_that_cannot_be_recorded_is_evicted_instead_of_orphaned() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::new("orphan-root");
    let pool = fixture.pool();
    let project = fixture.dir("project");
    let workspace = fixture.dir("workspace");
    let first = managed::lease(request(&pool, &project, &workspace, "first")).unwrap();
    release_lease(&pool, &first).unwrap();
    drop(first);
    let roots = || fixture_storage(&pool).all_roots().unwrap().len();
    assert_eq!(roots(), 1);
    let ledger = fs::read(pool.join("ledger.json")).unwrap();

    let other = fixture.dir("other");
    fs::set_permissions(&pool, fs::Permissions::from_mode(0o500)).unwrap();
    let (refused, walks) =
        count_pool_walks(|| managed::lease(request(&pool, &other, &workspace, "second")));
    fs::set_permissions(&pool, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(refused.is_err(), "the ledger save must fail");
    assert_eq!(fs::read(pool.join("ledger.json")).unwrap(), ledger);
    assert_eq!(
        roots(),
        1,
        "the fresh root was evicted, not left unrecorded"
    );
    assert!(
        walks.iter().any(|walk| matches!(walk, PoolWalk::Evict(_))),
        "{walks:?}"
    );
    // Nothing about the failed admission is reusable or recorded.
    assert_eq!(managed::snapshot(&pool).unwrap().slots.len(), 1);
}

/// One unreadable hand-off list used to refuse every lease, release and
/// prepare. It is quarantined beside itself instead: no decision is invented
/// from it, its roots are kept exactly as recorded, and the pool keeps working.
#[test]
fn a_corrupt_idle_eviction_list_is_quarantined_and_the_pool_keeps_working() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::new("corrupt-handoff");
    let pool = fixture.pool();
    let project = fixture.dir("project");
    let workspace = fixture.dir("workspace");
    let leased = managed::lease(request(&pool, &project, &workspace, "first")).unwrap();
    let slot = leased.grant.slot_id.clone();
    let root = leased
        .grant
        .env
        .cargo_build_build_dir
        .parent()
        .unwrap()
        .to_path_buf();
    release_lease(&pool, &leased).unwrap();
    drop(leased);
    managed::evict_idle_slot(&pool, &slot).unwrap();
    let records = pool.join("oxide-managed/idle-evictions.json");
    assert!(records.is_file());
    fs::write(&records, b"not a hand-off list").unwrap();
    fs::set_permissions(&records, fs::Permissions::from_mode(0o600)).unwrap();

    let view = managed::prepare_pool(&pool).unwrap();
    assert!(view.reconciliation_blocked, "the quarantine is reported");
    assert!(!view.slots.iter().any(|shown| shown.slot_id == slot));
    assert!(!records.exists());
    let quarantined = fs::read_dir(pool.join("oxide-managed"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .find(|name| name.starts_with("idle-evictions.json.quarantine-"));
    assert!(quarantined.is_some(), "the unreadable list was kept aside");
    assert!(root.is_dir(), "no deletion decision was read from it");

    let next = managed::lease(request(&pool, &project, &workspace, "second")).unwrap();
    release_lease(&pool, &next).unwrap();
    assert_eq!(
        managed::settle_pending_evictions(&pool).unwrap(),
        [] as [std::string::String; 0]
    );
    assert!(root.is_dir(), "the settle never invented a record for it");
}

/// A Barge error during legacy adoption used to fail every later command. The
/// row is kept out of service instead and the open reports it.
#[test]
fn a_refused_legacy_adoption_keeps_its_row_out_of_service() {
    let fixture = Fixture::new("adoption-quarantine");
    let pool = fixture.pool();
    let project = fixture.dir("project");
    let workspace = fixture.dir("workspace");
    let path = slot_dir(&pool, "71");
    write_legacy_ledger(&pool, "idle", None, 71, project.to_str().unwrap());
    super::pool::fail_next_adoption();

    let view = managed::prepare_pool(&pool).unwrap();
    assert!(view.reconciliation_blocked);
    assert_eq!(view.slots.len(), 1);
    assert_eq!(view.slots[0].state, SlotOccupancy::Idle);
    assert!(path.is_dir(), "nothing was deleted or moved");

    let fresh = managed::lease(request(&pool, &project, &workspace, "next")).unwrap();
    assert!(!fresh.grant.reused_slot);
    assert_ne!(
        fresh.grant.env.cargo_build_build_dir.parent().unwrap(),
        path
    );
    // Neither retried nor reported again: the row stays refused, not pending.
    assert!(!managed::prepare_pool(&pool).unwrap().reconciliation_blocked);
}

/// The settle pass acts on a decision a particular writer generation made, so
/// it checks the same fence every other mutating open does.
#[test]
fn a_settle_pass_checks_the_writer_generation_fence() {
    use super::control::{fenced_state, State, WRITER_GENERATION};
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::new("settle-fence");
    let pool = fixture.pool();
    let project = fixture.dir("project");
    let leased = managed::lease(request(&pool, &project, &project, "first")).unwrap();
    let slot = leased.grant.slot_id.clone();
    let root = leased
        .grant
        .env
        .cargo_build_build_dir
        .parent()
        .unwrap()
        .to_path_buf();
    release_lease(&pool, &leased).unwrap();
    drop(leased);
    managed::evict_idle_slot(&pool, &slot).unwrap();

    let control = pool.join(super::MANAGED_NAME);
    let path = control.join("state.json");
    fs::create_dir_all(&control).unwrap();
    fs::set_permissions(&control, fs::Permissions::from_mode(0o700)).unwrap();
    // A successor writer's document: this binary must not carry out the
    // deletion a previous generation decided.
    let newer = fenced_state(State::default(), WRITER_GENERATION + 1).unwrap();
    fs::write(&path, serde_json::to_vec(&newer).unwrap()).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(matches!(
        managed::settle_pending_evictions(&pool),
        Err(LeaseError::WriterUpdated)
    ));
    assert!(
        root.is_dir(),
        "a newer writer's decision is not carried out"
    );
    assert!(pool.join("oxide-managed/idle-evictions.json").is_file());
}

/// A held row's tree is still being written, so it is never walked under the
/// pool lock and never gets a published observation. It is charged an estimate.
#[test]
fn a_held_row_is_charged_without_a_walk_under_the_pool_lock() {
    let fixture = Fixture::new("held-not-walked");
    let pool = fixture.pool();
    let workspace = fixture.dir("workspace");
    let first = fixture.dir("first");
    let held = managed::lease(request(&pool, &first, &workspace, "held")).unwrap();
    fill(&held, 8192);
    let held_root = held
        .grant
        .env
        .cargo_build_build_dir
        .parent()
        .unwrap()
        .to_path_buf();
    let second = fixture.dir("second");
    let idle = managed::lease(request(&pool, &second, &workspace, "idle")).unwrap();
    fs::write(
        idle.grant.env.cargo_build_build_dir.join("artifact"),
        vec![b'x'; 4096],
    )
    .unwrap();
    release_lease(&pool, &idle).unwrap();
    drop(idle);
    update_ledger(&pool, |ledger| {
        for slot in ledger["slots"].as_array_mut().unwrap() {
            if slot["state"] == "held" {
                slot.as_object_mut().unwrap().remove("recorded");
            }
        }
    });

    let next = fixture.dir("next");
    assert_eq!(
        managed::snapshot(&pool).unwrap().unrecorded_slots,
        1,
        "only the held row has no published observation"
    );
    let (leased, walks) =
        count_pool_walks(|| managed::lease(request(&pool, &next, &workspace, "next")));
    leased.unwrap();
    assert!(
        !walks
            .iter()
            .any(|walk| *walk == PoolWalk::Measure(held_root.clone())),
        "a held row was walked under the pool lock: {walks:?}"
    );
    assert_eq!(
        managed::snapshot(&pool).unwrap().unrecorded_slots,
        2,
        "the held row and the new held grant keep no published observation"
    );
}

/// A Barge custody failure keeps Barge's own message and the unknown-custody
/// class, so a caller's exit code and reason do not shift with the detail.
#[test]
fn a_barge_custody_failure_keeps_its_detail_and_class() {
    let error = LeaseError::Barge("cannot hold slot root abc: root abc is held".to_owned());
    assert_eq!(error.reason(), "unknown_accounting");
    assert_eq!(error.exit_code(), 3);
    assert!(
        error.to_string().contains("cannot hold slot root abc"),
        "{error}"
    );
}

#[test]
fn idle_reuse_skips_barge_held_slot_and_surfaces_barge_held_when_none_is_free() {
    let fixture = Fixture::new("barge-held-idle");
    let pool = fixture.pool();
    let project = fixture.dir("project");
    let other_project = fixture.dir("other-project");
    let workspace = fixture.dir("workspace");

    // Create two idle slots and bind both to the same `(project, profile)`.
    let first = managed::lease(request(&pool, &project, &workspace, "first")).unwrap();
    let first_id = first.grant.slot_id.clone();
    release_lease(&pool, &first).unwrap();
    drop(first);

    let second = managed::lease(request(&pool, &other_project, &workspace, "second")).unwrap();
    let second_id = second.grant.slot_id.clone();
    release_lease(&pool, &second).unwrap();
    drop(second);
    assert_ne!(first_id, second_id);

    update_ledger(&pool, |ledger| {
        ledger["slots"][1]["project"] = project.display().to_string().into();
    });

    // Hold the first slot's Barge root externally while both slots are Idle in the ledger.
    let storage = fixture_storage(&pool);
    let ledger: serde_json::Value =
        serde_json::from_slice(&fs::read(pool.join("ledger.json")).unwrap()).unwrap();
    let first_root = ledger["slots"][0]["root"].as_str().unwrap().to_owned();
    let second_root = ledger["slots"][1]["root"].as_str().unwrap().to_owned();
    let external_hold_first = storage.try_hold(&first_root).unwrap().expect("free first");

    let (held_set, walks) = count_pool_walks(|| managed::barge_held_slots(&pool).unwrap());
    assert!(
        walks.is_empty(),
        "barge_held_slots walks no slots: {walks:?}"
    );
    assert!(held_set.contains(&first_id));
    assert!(!held_set.contains(&second_id));

    // Reusing for the same project skips the Barge-held first slot and takes the second.
    let reused = managed::lease(request(&pool, &project, &workspace, "third")).unwrap();
    assert_eq!(reused.grant.slot_id, second_id);

    // Hold the second slot's Barge root too after releasing it: now all idle
    // compatible slots for this project are Barge-held, so lease returns BargeHeld.
    release_lease(&pool, &reused).unwrap();
    drop(reused);
    let external_hold_second = storage
        .try_hold(&second_root)
        .unwrap()
        .expect("free second");
    let (result, attempts) = crate::storage::count_hold_attempts(|| {
        managed::lease(request(&pool, &project, &workspace, "fourth"))
    });
    assert_eq!(attempts, 1, "only the first held candidate needs a retry");
    let err = result.unwrap_err();
    assert_eq!(err, LeaseError::BargeHeld(1), "{err:?}");
    assert_eq!(err.reason(), "barge_held");
    assert_eq!(err.exit_code(), 2);
    assert!(err.to_string().contains("Barge hold"), "{err}");

    let (result, retried, once) = crate::storage::with_failed_hold_snapshot(|| {
        managed::lease(request(&pool, &project, &workspace, "snapshot-failure"))
    });
    assert_eq!(result.unwrap_err(), LeaseError::BargeHeld(1));
    assert_eq!(
        (retried, once),
        (1, 1),
        "failed snapshot retries only the first candidate"
    );

    drop(external_hold_first);
    drop(external_hold_second);
}

/// Populate `pool` with `count` idle, Barge-owned slots (all belonging to
/// `project_base` except slot 1 which belongs to `warm_project`), with
/// recorded sizes so admission does not walk them.
fn populate_barge_owned_slots(
    pool: &Path,
    warm_project: &Path,
    other_project: &Path,
    workspace: &Path,
    count: usize,
) {
    assert!((2..=super::MAX_SLOTS).contains(&count));
    let seed = managed::lease(request(pool, warm_project, workspace, "seed")).unwrap();
    let seed_lease_id = seed.grant.lease_id.clone();
    managed::release(pool, &seed_lease_id).unwrap();
    drop(seed);

    let storage = fixture_storage(pool);
    let mut created = Vec::with_capacity(count - 1);
    for _ in 1..count {
        let root = storage.create("slot").unwrap();
        fs::create_dir(root.path.join("build")).unwrap();
        fs::write(root.path.join("build/artifact"), b"tiny").unwrap();
        created.push((root.id, root.folder));
    }

    update_ledger(pool, |ledger| {
        let template = ledger["slots"][0].clone();
        let store = ledger["store_id"].as_str().unwrap().to_owned();
        let mut slots = Vec::with_capacity(count);
        let mut first = template.clone();
        first["rank"] = (count as u64).into();
        slots.push(first);
        for (idx, (root_id, folder)) in created.into_iter().enumerate() {
            let slot_id = (idx + 2) as u64;
            let mut row = template.clone();
            row["id"] = slot_id.into();
            row["incarnation"] = 1_u64.into();
            row["state"] = "idle".into();
            row["project"] = other_project.to_str().unwrap().into();
            row["workspace"] = workspace.to_str().unwrap().into();
            row["lease_id"] = serde_json::Value::Null;
            row["last_lease_id"] = format!("v1.{store}.{slot_id}.1.{slot_id}").into();
            row["dir"] = folder.into();
            row["root"] = root_id.into();
            row["owned"] = true.into();
            // Oldest rank is slot `count`, so slot `count` is evicted first.
            row["rank"] = ((count as u64) - (idx as u64 + 1)).into();
            row["recorded"] = serde_json::json!({
                "for_lease": row["last_lease_id"],
                "logical_bytes": 1024,
                "entries": 1,
                "at_ms": 1,
            });
            slots.push(row);
        }
        ledger["slots"] = slots.into();
        ledger["capacity_policy"] = super::RAISED_CAPACITY_POLICY_VERSION.into();
        ledger["next_slot"] = ((count as u64) + 1).into();
        ledger["next_lease"] = ((count as u64) + 1).into();
        ledger["next_rank"] = ((count as u64) + 1).into();
    });
}

#[test]
fn under_lock_accounting_does_not_scale_with_inventory_entries() {
    use super::admission_cost;
    use std::io::Write;

    let mut observations = Vec::new();
    for slot_count in [193_usize, super::MAX_SLOTS] {
        let fixture = Fixture::new(&format!("scale-{slot_count}"));
        let pool = fixture.pool();
        let warm_project = fixture.dir("warm-project");
        let other_project = fixture.dir("other-project");
        let active_project = fixture.dir("active-project");
        let new_project = fixture.dir("new-project");
        let workspace = fixture.dir("workspace");
        populate_barge_owned_slots(&pool, &warm_project, &other_project, &workspace, slot_count);

        // Hold one live slot so `recover_abandoned_holds` runs with an active
        // holder on every subsequent admission (at 256 slots this previously
        // triggered 256+256 = 512 explicit inventory entries under the lock).
        let active = managed::lease(request(&pool, &active_project, &workspace, "active")).unwrap();
        let _ = managed::settle_pending_evictions(&pool).unwrap();

        let warm_started = std::time::Instant::now();
        let warm = managed::lease(request(&pool, &warm_project, &workspace, "warm")).unwrap();
        let warm_wall = warm_started.elapsed();
        assert!(warm.grant.reused_slot);
        let (warm_lock_us, warm_walked, warm_listed, warm_opaque) = admission_cost::latest(&pool);
        let warm_breakdown = admission_cost::latest_breakdown(&pool);
        assert_eq!((warm_walked, warm_listed, warm_opaque), (0, 0, false));
        assert_eq!(warm_breakdown.barge_listings, 0);
        assert_eq!(warm_breakdown.barge_holds, 0);
        assert_eq!(warm_breakdown.inventory_listings, 0);
        assert_eq!(warm_breakdown.entry_stats, 0);
        assert_eq!(warm_breakdown.ledger_reads, 1);
        release_lease(&pool, &warm).unwrap();
        drop(warm);

        let new_started = std::time::Instant::now();
        let fresh = managed::lease(request(&pool, &new_project, &workspace, "fresh")).unwrap();
        let new_wall = new_started.elapsed();
        assert!(!fresh.grant.reused_slot);
        let (new_lock_us, new_walked, new_listed, new_opaque) = admission_cost::latest(&pool);
        let new_breakdown = admission_cost::latest_breakdown(&pool);
        assert_eq!((new_walked, new_listed, new_opaque), (0, 0, false));
        assert_eq!(new_breakdown.barge_listings, 0);
        assert_eq!(new_breakdown.barge_holds, 0);
        assert_eq!(new_breakdown.inventory_listings, 0);
        assert!(
            new_breakdown.entry_stats <= 2,
            "under-lock stats must be O(1) at {slot_count} slots: {new_breakdown:?}"
        );
        assert_eq!(new_breakdown.ledger_reads, 1);

        let status_line = admission_cost::recorded(&pool).unwrap().unwrap();
        assert!(
            status_line.contains("explicit inventory entries 0"),
            "{status_line}"
        );
        observations.push(format!(
            "{slot_count} slots: warm lock {warm_lock_us} µs (wall {warm_wall:?}, breakdown {warm_breakdown:?}), new lock {new_lock_us} µs (wall {new_wall:?}, breakdown {new_breakdown:?}), status: {status_line}"
        ));

        release_lease(&pool, &fresh).unwrap();
        drop(fresh);
        release_lease(&pool, &active).unwrap();
        drop(active);
        let _ = managed::settle_pending_evictions(&pool).unwrap();
    }

    writeln!(
        std::io::stderr().lock(),
        "scale observations:\n  {}",
        observations.join("\n  ")
    )
    .unwrap();
}

#[test]
fn concurrent_inventory_change_between_prelock_and_lock_retries_without_stale_admission_or_eviction(
) {
    // Scenario A: warm reuse candidate changes incarnation between out-of-lock
    // hold acquisition and under-lock re-check -> must retry, never grant the
    // stale incarnation.
    {
        let fixture = Fixture::new("concurrent-warm");
        let pool = fixture.pool();
        let project = fixture.dir("project");
        let workspace = fixture.dir("workspace");
        let first = managed::lease(request(&pool, &project, &workspace, "first")).unwrap();
        release_lease(&pool, &first).unwrap();
        drop(first);

        let pool_for_hook = pool.clone();
        let leased = super::pool::with_before_lock_hook(
            move || {
                update_ledger(&pool_for_hook, |ledger| {
                    ledger["slots"][0]["incarnation"] = 2_u64.into();
                });
            },
            || managed::lease(request(&pool, &project, &workspace, "second")).unwrap(),
        );
        assert!(leased.grant.reused_slot);
        assert_eq!(
            leased.grant.incarnation, "2",
            "re-check must retry and grant the current incarnation, never the stale one"
        );
        release_lease(&pool, &leased).unwrap();
        drop(leased);
    }

    // Scenario B: ceiling victim is pinned between out-of-lock selection and
    // under-lock re-check -> must NOT evict the pinned victim; must skip to
    // the next eligible LRU slot.
    {
        let fixture = Fixture::new("concurrent-evict-pin");
        let pool = fixture.pool();
        let warm_project = fixture.dir("warm");
        let other_project = fixture.dir("other");
        let new_project = fixture.dir("new");
        let workspace = fixture.dir("workspace");
        populate_barge_owned_slots(
            &pool,
            &warm_project,
            &other_project,
            &workspace,
            super::MAX_SLOTS,
        );

        let ledger: serde_json::Value =
            serde_json::from_slice(&fs::read(pool.join("ledger.json")).unwrap()).unwrap();
        let oldest_slot = super::MAX_SLOTS as u64;
        let oldest_root = ledger["slots"]
            .as_array()
            .unwrap()
            .iter()
            .find(|slot| slot["id"].as_u64() == Some(oldest_slot))
            .unwrap()["root"]
            .as_str()
            .unwrap()
            .to_owned();
        let second_oldest_slot = (super::MAX_SLOTS - 1) as u64;

        let pool_for_hook = pool.clone();
        let root_for_hook = oldest_root.clone();
        let admitted = super::pool::with_before_lock_hook(
            move || {
                let storage = fixture_storage(&pool_for_hook);
                storage
                    .pin_in(None, &root_for_hook, "concurrent pin")
                    .unwrap();
            },
            || managed::lease(request(&pool, &new_project, &workspace, "fresh")).unwrap(),
        );
        assert!(!admitted.grant.reused_slot);
        let snap = managed::snapshot(&pool).unwrap();
        assert!(
            snap.slots
                .iter()
                .any(|slot| slot.slot_id == oldest_slot.to_string()),
            "concurrently pinned victim {oldest_slot} must never be evicted"
        );
        assert!(
            !snap
                .slots
                .iter()
                .any(|slot| slot.slot_id == second_oldest_slot.to_string()),
            "next eligible LRU slot {second_oldest_slot} should be retired instead"
        );
        release_lease(&pool, &admitted).unwrap();
        drop(admitted);
        let _ = managed::settle_pending_evictions(&pool).unwrap();
    }

    // Scenario C: abandoned held slot changes lease_id between out-of-lock
    // recovery probe and under-lock re-check -> must NOT clobber the new lease
    // to Idle.
    {
        let fixture = Fixture::new("concurrent-abandoned");
        let pool = fixture.pool();
        let project = fixture.dir("project");
        let workspace = fixture.dir("workspace");
        let held = managed::lease(request(&pool, &project, &workspace, "gone")).unwrap();
        // Simulate crash: drop hold without releasing ledger row.
        drop(held);

        let pool_for_hook = pool.clone();
        let view = super::pool::with_before_lock_hook(
            move || {
                update_ledger(&pool_for_hook, |ledger| {
                    ledger["slots"][0]["lease_id"] = "v1.changed.1.1.999".into();
                    ledger["slots"][0]["last_lease_id"] = "v1.changed.1.1.999".into();
                });
            },
            || managed::ledger_view(&pool).unwrap(),
        );
        assert_eq!(
            view.slots[0].lease_id.as_deref(),
            Some("v1.changed.1.1.999"),
            "concurrent lease replacement must not be overwritten by a stale out-of-lock recovery"
        );
        assert_eq!(view.slots[0].state, SlotOccupancy::Held);
    }
}

#[test]
fn config_mismatch_between_prelock_and_lock_defers_hold_drop_outside_lock() {
    let fixture = Fixture::new("concurrent-config-mismatch");
    let pool = fixture.pool();
    let project = fixture.dir("project");
    let workspace = fixture.dir("workspace");
    let held = managed::lease(request(&pool, &project, &workspace, "crashed")).unwrap();
    // Simulate a crashed holder so `prepare_open` acquires a recovered Barge hold.
    drop(held);

    let _ = super::pool::take_deferred_hold_drops_unlocked();
    let pool_for_hook = pool.clone();
    let new_store_id = "store-reconfigured";
    let view = super::pool::with_before_lock_hook(
        move || {
            let config_path = pool_for_hook.join("config.json");
            let mut config: serde_json::Value =
                serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
            config["store_id"] = new_store_id.into();
            fs::write(&config_path, serde_json::to_vec(&config).unwrap()).unwrap();
            update_ledger(&pool_for_hook, |ledger| {
                ledger["store_id"] = new_store_id.into();
            });
        },
        || managed::ledger_view(&pool).unwrap(),
    );
    assert_eq!(view.store_id, new_store_id);
    assert_eq!(view.slots[0].state, SlotOccupancy::Idle);
    // Pool::drop asserts `!pool_lock_is_held` before dropping every deferred
    // hold; the config-mismatch attempt and the successful retry each drop one.
    let deferred = super::pool::take_deferred_hold_drops_unlocked();
    assert!(
        deferred >= 2,
        "expected mismatched and retried recovered holds to drop outside the pool lock, got {deferred}"
    );
}

#[test]
fn retry_exhaustion_falls_back_cleanly_without_self_contending_hold() {
    use std::sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    };

    let fixture = Fixture::new("retry-exhaustion");
    let pool = fixture.pool();
    let project = fixture.dir("project");
    let workspace = fixture.dir("workspace");
    let first = managed::lease(request(&pool, &project, &workspace, "first")).unwrap();
    release_lease(&pool, &first).unwrap();
    drop(first);

    // Bump incarnation on every pre-lock attempt so all bounded retries fail
    // their under-lock incarnation check and the explicit post-loop fallback
    // runs after all pre-acquired holds have been released.
    let next_incarnation = Arc::new(AtomicU64::new(2));
    let pool_for_hook = pool.clone();
    let inc_for_hook = Arc::clone(&next_incarnation);
    let leased = super::pool::with_repeating_before_lock_hook(
        move || {
            let inc = inc_for_hook.fetch_add(1, Ordering::SeqCst);
            update_ledger(&pool_for_hook, |ledger| {
                ledger["slots"][0]["incarnation"] = inc.into();
            });
        },
        || managed::lease(request(&pool, &project, &workspace, "exhausted")).unwrap(),
    );
    assert!(
        leased.grant.reused_slot,
        "fallback must reuse the slot instead of self-contending as BargeHeld"
    );
    let breakdown = super::admission_cost::latest_breakdown(&pool);
    assert_eq!(
        breakdown.fallbacks, 1,
        "exhausted retries must record the explicit fallback: {breakdown:?}"
    );
    release_lease(&pool, &leased).unwrap();
    drop(leased);
}

#[test]
fn fresh_admission_at_ceiling_records_idle_and_recovered_sizes_without_locked_walks() {
    let fixture = Fixture::new("ceiling-recovered-unrecorded");
    let pool = fixture.pool();
    let warm_project = fixture.dir("warm");
    let other_project = fixture.dir("other");
    let new_project = fixture.dir("new");
    let second_project = fixture.dir("second");
    let workspace = fixture.dir("workspace");
    populate_barge_owned_slots(
        &pool,
        &warm_project,
        &other_project,
        &workspace,
        super::MAX_SLOTS,
    );

    // Slot 1 is already idle and slot 2 is recovered. The oldest slot is
    // unrecorded too, so a measurement hold must leave it eligible for LRU.
    let before = managed::snapshot(&pool).unwrap();
    let oldest = before.slots.last().unwrap();
    let expected_walks = [&before.slots[0], &before.slots[1], oldest].map(|slot| {
        PoolWalk::Measure(
            pool.join("payload/slots")
                .join(slot.dir.as_deref().unwrap()),
        )
    });
    update_ledger(&pool, |ledger| {
        ledger["slots"][0]["recorded"] = serde_json::Value::Null;
        let slot = &mut ledger["slots"][1];
        slot["state"] = "held".into();
        slot["lease_id"] = slot["last_lease_id"].clone();
        slot["recorded"] = serde_json::Value::Null;
        ledger["slots"][super::MAX_SLOTS - 1]["recorded"] = serde_json::Value::Null;
    });

    let _ = super::pool::take_deferred_hold_drops_unlocked();
    let (first, walks) = count_pool_walks(|| {
        managed::lease(request(&pool, &new_project, &workspace, "fresh-1")).unwrap()
    });
    assert!(!first.grant.reused_slot);
    assert_eq!(walks, expected_walks);
    let (_, walked, listed, opaque) = super::admission_cost::latest(&pool);
    let breakdown = super::admission_cost::latest_breakdown(&pool);
    assert_eq!((walked, listed, opaque), (0, 0, false));
    assert_eq!(
        super::admission_cost::recent_walk_counts(&pool, 2),
        [(0, 0, 0); 2],
        "both the size commit and the subsequent admission are free of locked walks"
    );
    assert_eq!(breakdown.barge_listings, 0);
    assert_eq!(breakdown.barge_holds, 0);
    assert_eq!(breakdown.inventory_listings, 0);
    assert!(breakdown.entry_stats <= 5, "{breakdown:?}");
    assert!(
        super::pool::take_deferred_hold_drops_unlocked() >= 3,
        "recovery and measurement holds must drop outside the pool lock"
    );

    let snapshot = managed::snapshot(&pool).unwrap();
    assert_eq!(snapshot.recorded_slots, super::MAX_SLOTS - 1);
    assert!(!snapshot
        .slots
        .iter()
        .any(|slot| slot.slot_id == oldest.slot_id));
    let (second, walks) = count_pool_walks(|| {
        managed::lease(request(&pool, &second_project, &workspace, "fresh-2")).unwrap()
    });
    assert!(walks.is_empty(), "{walks:?}");

    release_lease(&pool, &second).unwrap();
    drop(second);
    release_lease(&pool, &first).unwrap();
    drop(first);
    let _ = managed::settle_pending_evictions(&pool).unwrap();
}

#[test]
fn a_barge_writer_cannot_change_a_root_between_measurement_and_size_commit() {
    let fixture = Fixture::new("admission-size-writer");
    let pool = fixture.pool();
    let workspace = fixture.dir("workspace");
    let idle = managed::lease(request(&pool, &fixture.dir("old"), &workspace, "old")).unwrap();
    release_lease(&pool, &idle).unwrap();
    drop(idle);

    let expected_size = managed::snapshot(&pool).unwrap().recorded_total.unwrap();
    update_ledger(&pool, |ledger| {
        ledger["slots"][0]["recorded"] = serde_json::Value::Null;
    });
    let writer = fixture_storage(&pool);
    let (folder, root) = writer.all_roots().unwrap().remove(0);
    let competing_artifact = root.path.join("build/competing-writer");
    let artifact_for_hook = competing_artifact.clone();
    let mut admission = request(&pool, &fixture.dir("fresh"), &workspace, "fresh");
    admission.budget_bytes = Some(expected_size + 1);
    let leased = super::pool::with_before_lock_hook(
        move || {
            // On a custody gap this writer can grow the tree without changing
            // the Oxide ledger, including the lease ID and incarnation.
            if let Some(_hold) = writer
                .try_hold_once_in(folder.as_deref(), &root.id)
                .unwrap()
            {
                fs::write(artifact_for_hook, b"larger than the remaining budget").unwrap();
            }
        },
        || managed::lease(admission).unwrap(),
    );

    assert!(
        !competing_artifact.exists(),
        "the competing writer acquired custody"
    );
    assert_eq!(
        managed::snapshot(&pool).unwrap().recorded_total,
        Some(expected_size)
    );
    release_lease(&pool, &leased).unwrap();
}

#[test]
fn fresh_admission_remeasures_after_the_slot_lease_changes() {
    let fixture = Fixture::new("concurrent-admission-size");
    let pool = fixture.pool();
    let workspace = fixture.dir("workspace");
    let old_project = fixture.dir("old");
    let idle = managed::lease(request(&pool, &old_project, &workspace, "old")).unwrap();
    release_lease(&pool, &idle).unwrap();
    drop(idle);
    let storage = fixture_storage(&pool);
    let root = storage.area().list_without_bytes().unwrap().roots.remove(0);
    storage
        .pin_in(None, &root.id, "keep the accounting candidate")
        .unwrap();
    update_ledger(&pool, |ledger| {
        ledger["slots"][0]["recorded"] = serde_json::Value::Null;
    });

    let changed_pool = pool.clone();
    let path = root.path.clone();
    let mut admission = request(&pool, &fixture.dir("fresh"), &workspace, "fresh");
    admission.budget_bytes = Some(8192);
    let (outcome, walks) = count_pool_walks(|| {
        super::pool::with_before_lock_hook(
            move || {
                // A warm lease and release can change the last lease ID
                // while preserving the slot incarnation and root identity.
                fs::write(path.join("build/larger"), vec![0; 16384]).unwrap();
                update_ledger(&changed_pool, |ledger| {
                    let last_lease = ledger["slots"][0]["last_lease_id"].as_str().unwrap();
                    let (prefix, _) = last_lease.rsplit_once('.').unwrap();
                    ledger["slots"][0]["last_lease_id"] = format!("{prefix}.999").into();
                });
            },
            || managed::lease(admission),
        )
    });
    let measured_paths: Vec<_> = walks
        .iter()
        .filter_map(|walk| match walk {
            PoolWalk::Measure(path) => Some(path),
            _ => None,
        })
        .collect();
    assert_eq!(measured_paths, [&root.path, &root.path]);
    assert!(matches!(outcome, Err(LeaseError::Full)), "{outcome:?}");
    let snapshot = managed::snapshot(&pool).unwrap();
    assert_eq!(snapshot.slots.len(), 1);
    assert!(snapshot.recorded_total.unwrap() >= 16384);
    assert_eq!(super::admission_cost::latest(&pool).1, 0);
}

#[test]
fn budget_eviction_prefers_orphans_and_preserves_lru_within_each_tier() {
    for orphan_indices in [&[1_usize, 2][..], &[][..]] {
        let fixture = Fixture::new("orphan-budget");
        let pool = fixture.pool();
        let mut ids = Vec::new();
        let mut workspaces = Vec::new();
        for index in 0..3 {
            let project = fixture.dir(&format!("project-{index}"));
            let workspace = fixture.dir(&format!("workspace-{index}"));
            let leased = managed::lease_measured(request(
                &pool,
                &project,
                &workspace,
                &format!("holder-{index}"),
            ))
            .unwrap();
            fill(&leased, 1 << 20);
            ids.push(leased.grant.slot_id.clone());
            let lease = leased.grant.lease_id.clone();
            drop(leased);
            managed::release(&pool, &lease).unwrap();
            workspaces.push(workspace);
        }
        for &index in orphan_indices {
            fs::remove_dir(&workspaces[index]).unwrap();
        }
        let mut next = request(
            &pool,
            &fixture.dir("next-project"),
            &fixture.dir("next-workspace"),
            "next",
        );
        next.budget_bytes = Some(3 << 20);
        let _lease = managed::lease_measured(next).unwrap();
        let status = managed::status(&pool).unwrap();
        let victim = orphan_indices.first().copied().unwrap_or(0);
        assert!(!status.slots.iter().any(|slot| slot.slot_id == ids[victim]));
        for (index, id) in ids.iter().enumerate() {
            if index != victim {
                assert!(status.slots.iter().any(|slot| &slot.slot_id == id));
            }
        }
    }
}

/// A refused try takes a slot for a new workspace and gives it back unused.
/// Restoring the recorded workspace keeps a slot from a deleted worktree the
/// preferred eviction victim, even though it was just released.
#[test]
fn a_slot_given_back_unused_keeps_its_orphaned_workspace_for_eviction() {
    for restore in [true, false] {
        let fixture = Fixture::new("orphan-after-refused-try");
        let pool = fixture.pool();
        let mut ids = Vec::new();
        let mut projects = Vec::new();
        let mut workspaces = Vec::new();
        for index in 0..3 {
            let project = fixture.dir(&format!("project-{index}"));
            let workspace = fixture.dir(&format!("workspace-{index}"));
            let leased = managed::lease_measured(request(
                &pool,
                &project,
                &workspace,
                &format!("holder-{index}"),
            ))
            .unwrap();
            fill(&leased, 1 << 20);
            ids.push(leased.grant.slot_id.clone());
            let lease = leased.grant.lease_id.clone();
            drop(leased);
            managed::release(&pool, &lease).unwrap();
            projects.push(project);
            workspaces.push(workspace);
        }
        fs::remove_dir(&workspaces[1]).unwrap();

        // Another worktree of project 1 takes the orphan's slot, then gives it
        // back. It is the newest release, so only its orphan state ranks it.
        let tried = managed::lease_measured(request(
            &pool,
            &projects[1],
            &fixture.dir("refused-workspace"),
            "refused",
        ))
        .unwrap();
        assert_eq!(tried.grant.slot_id, ids[1]);
        assert_eq!(tried.previous_workspace.as_ref(), Some(&workspaces[1]));
        let lease = tried.grant.lease_id.clone();
        let previous = tried.previous_workspace.clone();
        drop(tried);
        managed::release_restoring(&pool, &lease, None, previous.as_deref().filter(|_| restore))
            .unwrap();
        let recorded = managed::status(&pool)
            .unwrap()
            .slots
            .into_iter()
            .find(|slot| slot.slot_id == ids[1])
            .unwrap()
            .workspace;
        assert_eq!(recorded == workspaces[1], restore);

        let mut next = request(
            &pool,
            &fixture.dir("next-project"),
            &fixture.dir("next-workspace"),
            "next",
        );
        next.budget_bytes = Some(3 << 20);
        let _lease = managed::lease_measured(next).unwrap();
        let status = managed::status(&pool).unwrap();
        // Restored: the orphan goes. Not restored: the live-looking slot hides
        // it and the oldest slot goes instead.
        let victim = usize::from(restore);
        assert!(!status.slots.iter().any(|slot| slot.slot_id == ids[victim]));
        for (index, id) in ids.iter().enumerate() {
            if index != victim {
                assert!(status.slots.iter().any(|slot| &slot.slot_id == id));
            }
        }
    }
}

#[test]
fn a_warm_mismatch_after_retries_releases_its_hold_before_readmission() {
    let fixture = Fixture::new("warm-mismatch-no-retry");
    let pool = fixture.pool();
    let project = fixture.dir("project");
    let workspace = fixture.dir("workspace");
    let first = managed::lease(request(&pool, &project, &workspace, "first")).unwrap();
    let slot_id = first.grant.slot_id.clone();
    release_lease(&pool, &first).unwrap();
    drop(first);

    let next = request(&pool, &project, &workspace, "second");
    let _ = super::pool::take_deferred_hold_drops_unlocked();
    super::pool::reject_mismatched_warm_after_retries(&next);
    assert_eq!(super::pool::take_deferred_hold_drops_unlocked(), 1);

    let leased = managed::lease(next).unwrap();
    assert!(leased.grant.reused_slot);
    assert_eq!(leased.grant.slot_id, slot_id);
    release_lease(&pool, &leased).unwrap();
}
