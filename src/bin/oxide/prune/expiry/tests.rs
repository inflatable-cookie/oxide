use super::*;
use crate::prune::{
    compact, coverage_line, mark_incomplete, note_reservation, output_area, ready_registry,
    seed_test_registry, write_registry, Applied, Coverage, InventoryGap, MAX_ROWS, REGISTRY_FILE,
    ROW_LIMIT, SNAPSHOT_TIME,
};
use std::cell::Cell;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::time::{SystemTime, UNIX_EPOCH};

/// Write one Oxide owner marker for `checkout` into `root`.
fn write_marker_at(root: &Path, checkout: &Path, checkout_uuid: Option<&str>, volume_uuid: &str) {
    let marker = serde_json::json!({
        "version": "oxide.outputs.root/2",
        "checkout": checkout,
        "checkout_id": crate::identity::digest(&checkout.to_string_lossy()),
        "label": "checkout",
        "recipe": outputs::RECIPE_PUBLIC,
        "kind": "external",
        "volume_uuid": volume_uuid,
        "nonce": "a".repeat(32),
        "checkout_volume_uuid": checkout_uuid,
        "generation": 1,
        "created_ms": 1,
    });
    let path = root.join(outputs::MARKER);
    fs::write(&path, serde_json::to_vec(&marker).unwrap()).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
}

struct Fixture {
    _temp: crate::test_fixture::TempDir,
    store: Store,
    checkout: PathBuf,
    root: barge::Root,
    area: barge::Area,
}

impl Fixture {
    fn new() -> Self {
        let temp = crate::test_fixture::TempDir::new("oxide-expiry").unwrap();
        let home = temp.path().canonicalize().unwrap();
        let checkout = home.join("checkout");
        fs::create_dir(&checkout).unwrap();
        let store = Store::for_tests(&home.join("pool"));
        let control = store.owner_control();
        seed_test_registry(control).unwrap();
        let selected = Selected {
            kind: RootKind::External,
            root: home.join("oxide-outputs/placeholder"),
            volume_uuid: checkout_volume_uuid(&home),
            nonce: None,
            generation: 1,
        };
        let area = output_area(control, &selected).unwrap();
        let root = area.create_root("outputs").unwrap();
        area.pin(&root.id, "selected by Oxide").unwrap();
        let fixture = Self {
            _temp: temp,
            store,
            checkout,
            root,
            area,
        };
        fixture.write_marker(checkout_volume_uuid(&fixture.checkout).as_deref());
        fixture
    }

    fn write_marker(&self, checkout_uuid: Option<&str>) {
        let volume = self.area.volume().spec().uuid.clone();
        write_marker_at(&self.root.path, &self.checkout, checkout_uuid, &volume);
    }

    /// More roots in the same area, each claiming the fixture's checkout.
    fn add_roots(&self, count: usize) -> Vec<barge::Root> {
        let uuid = checkout_volume_uuid(&self.checkout);
        let volume = self.area.volume().spec().uuid.clone();
        (0..count)
            .map(|_| {
                let root = self.area.create_root("outputs").unwrap();
                write_marker_at(&root.path, &self.checkout, uuid.as_deref(), &volume);
                root
            })
            .collect()
    }

    /// A second output area, under its own mount, whose single root claims the
    /// fixture's checkout. Listing one area is the unit that cannot be split.
    fn add_area_root(&self) -> barge::Root {
        let mount = self.checkout.parent().unwrap().join("second");
        fs::create_dir_all(mount.join("oxide-outputs")).unwrap();
        let selected = Selected {
            kind: RootKind::External,
            root: mount.join("oxide-outputs/placeholder"),
            volume_uuid: checkout_volume_uuid(&mount),
            nonce: None,
            generation: 1,
        };
        let area = output_area(self.control(), &selected).unwrap();
        let root = area.create_root("outputs").unwrap();
        let volume = area.volume().spec().uuid.clone();
        let uuid = checkout_volume_uuid(&self.checkout);
        write_marker_at(&root.path, &self.checkout, uuid.as_deref(), &volume);
        root
    }

    fn control(&self) -> &Path {
        self.store.owner_control()
    }

    fn preview(&self, registry: &Registry) -> Preview {
        self.preview_with(
            registry,
            &Pass::until(Instant::now() + Duration::from_secs(10)),
        )
    }

    fn preview_with(&self, registry: &Registry, pass: &Pass<'_>) -> Preview {
        preview(self.control(), registry, Policy::current(7), pass)
    }
}

#[test]
fn gone_checkout_releases_a_recorded_pin() {
    let fixture = Fixture::new();
    let mut registry = ready_registry(fixture.control()).unwrap();
    let owner = owner(&fixture.root.path, &fixture.root.id, &[]).unwrap();
    let marker = owner.marker;
    registry.rows.push(
        serde_json::from_value(serde_json::json!({
            "checkout_id": marker.checkout_id,
            "checkout": fixture.checkout,
            "checkout_volume_uuid": owner.checkout_uuid,
            "receipt": outputs::receipt_path_public(fixture.control(), &marker.checkout_id),
            "member": "debug",
            "root": fixture.root.path,
            "barge_id": fixture.root.id,
            "root_kind": "external",
            "volume_uuid": marker.volume_uuid(),
            "recipe": outputs::RECIPE_PUBLIC,
            "nonce": marker.nonce(),
            "generation": marker.generation(),
            "marker_digest": owner.digest,
            "selected": true,
            "pending": false,
        }))
        .unwrap(),
    );
    write_registry(fixture.control(), &registry).unwrap();
    fs::remove_dir(&fixture.checkout).unwrap();
    let plan = fixture.preview(&registry);
    assert_eq!(plan.roots.len(), 1);
    assert_eq!(
        plan.roots[0].expiry.as_ref().unwrap().reason,
        Reason::CheckoutGone
    );
    assert_eq!(
        apply_plan(
            &fixture.store,
            &registry,
            &plan,
            Policy::current(7),
            Instant::now() + SNAPSHOT_TIME,
            false
        )
        .unwrap()
        .not_freed,
        0
    );
    assert!(!fixture.root.path.exists());
    assert_eq!(ready_registry(fixture.control()).unwrap().rows, []);
}

#[test]
fn unregistered_owned_root_expires_but_a_hold_protects_it() {
    let fixture = Fixture::new();
    let registry = ready_registry(fixture.control()).unwrap();
    fs::remove_dir(&fixture.checkout).unwrap();
    let plan = fixture.preview(&registry);
    assert_eq!(plan.roots.len(), 1);
    let hold = fixture
        .area
        .hold(&fixture.root.id, barge::Mode::Shared)
        .unwrap();
    assert_eq!(fixture.preview(&registry).roots, []);
    assert_eq!(
        apply_plan(
            &fixture.store,
            &registry,
            &plan,
            Policy::current(7),
            Instant::now() + SNAPSHOT_TIME,
            false
        )
        .unwrap()
        .not_freed,
        1
    );
    assert!(
        fixture
            .area
            .list_without_bytes()
            .unwrap()
            .get(&fixture.root.id)
            .unwrap()
            .pinned
    );
    drop(hold);
    assert_eq!(
        apply_plan(
            &fixture.store,
            &registry,
            &plan,
            Policy::current(7),
            Instant::now() + SNAPSHOT_TIME,
            false
        )
        .unwrap()
        .not_freed,
        0
    );
    assert!(!fixture.root.path.exists());
}

#[test]
fn expiry_rechecks_checkout_use_after_planning() {
    let fixture = Fixture::new();
    let registry = ready_registry(fixture.control()).unwrap();
    let policy = Policy {
        ttl_days: 0,
        now_ms: crate::process::now_ms() + DAY_MS,
    };
    let deadline = Instant::now() + SNAPSHOT_TIME;
    let plan = preview(fixture.control(), &registry, policy, &Pass::until(deadline));
    assert_eq!(plan.roots.len(), 1);

    // A command can begin preparing while a previously generated plan waits
    // to apply. It has no Barge output hold until it binds after admission.
    let queued = fixture.store.lock_output_use(&fixture.checkout).unwrap();
    let apply = || {
        apply_plan(
            &fixture.store,
            &registry,
            &plan,
            policy,
            Instant::now() + SNAPSHOT_TIME,
            false,
        )
        .unwrap()
        .not_freed
    };
    assert_eq!(apply(), 1);
    assert!(fixture.root.path.is_dir());
    drop(queued);
    assert_eq!(apply(), 0);
    assert!(!fixture.root.path.exists());
}

#[test]
fn unknown_checkout_volume_keeps_the_owned_root() {
    let fixture = Fixture::new();
    let registry = ready_registry(fixture.control()).unwrap();
    fixture.write_marker(Some("00000000-0000-0000-0000-000000000000"));
    fs::remove_dir(&fixture.checkout).unwrap();
    assert_eq!(fixture.preview(&registry).roots, []);
    assert!(fixture.root.path.is_dir());
}

#[test]
fn removed_checkout_ancestors_make_the_owned_root_eligible() {
    let mut fixture = Fixture::new();
    let registry = ready_registry(fixture.control()).unwrap();
    let uuid = checkout_volume_uuid(&fixture.checkout).unwrap();
    fixture.checkout = fixture.checkout.join("grandparent/parent/checkout");
    fs::create_dir_all(&fixture.checkout).unwrap();
    fixture.write_marker(Some(&uuid));
    fs::remove_dir_all(fixture.checkout.ancestors().nth(2).unwrap()).unwrap();
    let plan = fixture.preview(&registry);
    assert_eq!(plan.roots.len(), 1);
    assert_eq!(
        plan.roots[0].expiry.as_ref().unwrap().reason,
        Reason::CheckoutGone
    );
}

#[test]
fn missing_checkout_ancestors_are_proven_on_the_recorded_volume() {
    let temp = crate::test_fixture::TempDir::new("oxide-expiry-ancestors").unwrap();
    let base = temp.path().canonicalize().unwrap();
    let parent = base.join("grandparent/parent");
    let checkout = parent.join("checkout");
    fs::create_dir_all(&checkout).unwrap();
    let uuid = checkout_volume_uuid(&checkout).unwrap();
    fs::remove_dir_all(base.join("grandparent")).unwrap();
    assert!(checkout_state(&checkout, Some(&uuid)) == Checkout::Gone);
    assert!(
        checkout_state(&checkout, Some("00000000-0000-0000-0000-000000000000"))
            == Checkout::Unknown
    );
}

#[test]
fn symlinked_ancestor_is_unknown() {
    use std::os::unix::fs::symlink;
    let temp = crate::test_fixture::TempDir::new("oxide-expiry-symlink").unwrap();
    let base = temp.path().canonicalize().unwrap();
    let target = base.join("target");
    fs::create_dir(&target).unwrap();
    let uuid = checkout_volume_uuid(&target).unwrap();
    symlink(&target, base.join("ancestor")).unwrap();
    assert!(
        checkout_state(&base.join("ancestor/missing/checkout"), Some(&uuid)) == Checkout::Unknown
    );
}

#[test]
#[allow(unsafe_code, reason = "Calls libc geteuid")]
fn unreadable_ancestor_is_unknown() {
    struct RestorePermissions(PathBuf);
    impl Drop for RestorePermissions {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o700));
        }
    }
    // SAFETY: geteuid has no preconditions; root can read mode 000.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let temp = crate::test_fixture::TempDir::new("oxide-expiry-unreadable").unwrap();
    let base = temp.path().canonicalize().unwrap();
    let ancestor = base.join("ancestor");
    fs::create_dir(&ancestor).unwrap();
    let uuid = checkout_volume_uuid(&ancestor).unwrap();
    fs::set_permissions(&ancestor, fs::Permissions::from_mode(0o000)).unwrap();
    let _restore = RestorePermissions(ancestor.clone());
    let state = checkout_state(&ancestor.join("missing/checkout"), Some(&uuid));
    assert!(state == Checkout::Unknown);
}

#[test]
fn full_registry_compacts_and_allows_new_reservations() {
    let fixture = Fixture::new();
    let mut registry = ready_registry(fixture.control()).unwrap();
    let marker = outputs::read_marker_for_prune(&fixture.root.path).unwrap();
    for index in 0..MAX_ROWS {
        registry.rows.push(
            serde_json::from_value(serde_json::json!({
                "checkout_id": marker.checkout_id,
                "checkout": fixture.checkout,
                "receipt": outputs::receipt_path_public(fixture.control(), &marker.checkout_id),
                "member": "debug",
                "root": fixture.root.path.with_file_name(format!("removed-{index}")),
                "root_kind": "external",
                "volume_uuid": marker.volume_uuid(),
                "recipe": outputs::RECIPE_PUBLIC,
                "generation": 1,
                "selected": false,
                "pending": false,
            }))
            .unwrap(),
        );
    }
    let removed = registry.rows[0].root.clone();
    registry.rows[0].barge_id = Some("retired-barge-id".to_owned());
    mark_incomplete(&mut registry, ROW_LIMIT).unwrap();
    write_registry(fixture.control(), &registry).unwrap();
    let absent = absent_rows(&registry, Instant::now() + SNAPSHOT_TIME);
    compact(
        fixture.control(),
        &registry,
        &absent,
        &HashMap::new(),
        Instant::now() + SNAPSHOT_TIME,
    )
    .unwrap();
    assert!(matches!(
        retired::read(fixture.control(), &removed).unwrap(),
        Some(retired::Identity::Retired)
    ));
    let mut compacted = ready_registry(fixture.control()).unwrap();
    assert_eq!(compacted.rows.len(), 0);
    assert!(compacted.complete && compacted.incomplete.is_none());
    // Compaction writes once using the current revision, even when a
    // completed scan had no eviction candidates.
    assert!(compacted.revision > registry.revision);
    let receipt: Receipt = serde_json::from_value(serde_json::json!({
        "version": "oxide.outputs.transition/3",
        "checkout": fixture.checkout,
        "checkout_id": marker.checkout_id,
        "generation": 1,
        "state": "committed",
        "layout": "profile",
        "links": [],
        "roots": [],
        "updated_ms": 1,
        "reserved": {
            "id": "a".repeat(32),
            "nonce": "b".repeat(32),
            "kind": "external",
            "root": fixture.root.path,
            "volume_uuid": marker.volume_uuid(),
            "generation": 2,
            "created_ms": 1,
        },
    }))
    .unwrap();
    note_reservation(
        &mut compacted,
        &receipt,
        &outputs::receipt_path_public(fixture.control(), &marker.checkout_id),
        None,
        None,
    )
    .unwrap();
    assert_eq!(compacted.rows.len(), 1);
}

#[test]
fn hourly_attempt_is_persistent_and_exclusive() {
    let fixture = Fixture::new();
    let directory = registry_dir(fixture.control());
    let first = claim_attempt(&directory).unwrap().unwrap();
    assert!(claim_attempt(&directory).unwrap().is_none());
    drop(first);
    assert!(claim_attempt(&directory).unwrap().is_none());
    let stamp = File::options()
        .write(true)
        .open(directory.join(STAMP))
        .unwrap();
    stamp
        .set_modified(
            SystemTime::now()
                .checked_sub(AUTO_INTERVAL + Duration::from_secs(1))
                .unwrap_or(UNIX_EPOCH),
        )
        .unwrap();
    assert!(claim_attempt(&directory).unwrap().is_some());
    assert!(claim_attempt(&directory).unwrap().is_none());
}

/// A pass whose deadline expires says how far it got, and the plan it returns
/// names only roots it actually examined. Every candidate here is eligible, so
/// the plan's length is the number of roots the pass reached.
#[test]
fn a_spent_deadline_reports_partial_coverage() {
    let fixture = Fixture::new();
    let registry = ready_registry(fixture.control()).unwrap();
    fixture.add_roots(4);
    fs::remove_dir(&fixture.checkout).unwrap();
    let complete = fixture.preview(&registry);
    assert_eq!(complete.coverage.examined, 5);
    assert!(complete.coverage.complete());
    assert_eq!(complete.roots.len(), 5);

    // A clock that advances one second per observation, against a three-second
    // budget: the pass stops after its first root instead of at wall time.
    let start = Instant::now();
    let ticks = Cell::new(0_u64);
    let clock = || {
        let now = start + Duration::from_secs(ticks.get());
        ticks.set(ticks.get() + 1);
        now
    };
    // Listing stays open; the examination window is two seconds.
    let mut pass = Pass::until(start + Duration::from_secs(600));
    pass.examine_window = Duration::from_secs(2);
    pass.clock = Some(&clock);
    let partial = fixture.preview_with(&registry, &pass);
    assert!(!partial.coverage.complete());
    assert_eq!(partial.coverage.total(), 5);
    // The deadline cut the walk short, not the inventory: five candidates were
    // found and fewer than five were examined.
    assert!(partial.coverage.examined >= 1);
    assert!(partial.coverage.examined < 5);
    assert_eq!(partial.coverage.inventory, None);
    assert_eq!(partial.roots.len(), partial.coverage.examined);
    assert!(partial
        .roots
        .iter()
        .all(|root| complete.roots.contains(root)));
    assert!(coverage_line(&partial.coverage).contains("the plan is partial"));

    // The automatic pass bounds how many roots it starts evicting, not how far
    // it looks, and stops after the root that filled the batch.
    let mut pass = Pass::until(Instant::now() + Duration::from_secs(10));
    pass.plan_limit = Some(2);
    let bounded = fixture.preview_with(&registry, &pass);
    assert_eq!(bounded.roots.len(), 2);
    assert_eq!(bounded.coverage.examined, 2);
    assert_eq!(bounded.coverage.deferred, 3);
    assert!(!bounded.coverage.complete());
}

#[test]
fn complete_coverage_states_what_was_examined() {
    let complete = Coverage {
        examined: 5,
        deferred: 0,
        inventory: None,
    };
    assert_eq!(coverage_line(&complete), "oxide: examined 5 output root(s)");
    let partial = Coverage {
        examined: 2,
        deferred: 3,
        inventory: None,
    };
    assert_eq!(
        coverage_line(&partial),
        "oxide: the plan is partial: examined 2 of 5 output root(s); 3 deferred to a later pass"
    );
    // A gap names its cause, so a permanently unreadable account does not read
    // like a deadline that stopped a scan.
    let truncated = Coverage {
        examined: 2,
        deferred: 0,
        inventory: Some(InventoryGap::Window),
    };
    assert_eq!(
        coverage_line(&truncated),
        "oxide: the plan is partial: examined 2 of 2 output root(s); 0 deferred to a later pass; the time budget ended before every output area was listed"
    );
    let unreadable = Coverage {
        examined: 2,
        deferred: 0,
        inventory: Some(InventoryGap::Unreadable),
    };
    assert_eq!(
        coverage_line(&unreadable),
        "oxide: the plan is partial: examined 2 of 2 output root(s); 0 deferred to a later pass; an output account or area could not be read"
    );
    let capped = Coverage {
        examined: 2,
        deferred: 0,
        inventory: Some(InventoryGap::AccountCap),
    };
    assert_eq!(
        coverage_line(&capped),
        "oxide: the plan is partial: examined 2 of 2 output root(s); 0 deferred to a later pass; the account limit ended the area listing"
    );
}

/// Bounded passes resume after the previous pass's last candidate, so a full
/// cycle examines every root. Nothing here is eligible, so only the resume
/// position can move a pass past the same prefix.
#[test]
fn successive_bounded_passes_cover_every_root() {
    let fixture = Fixture::new();
    let registry = ready_registry(fixture.control()).unwrap();
    fixture.add_roots(5);
    let mut resume = Resume::default();
    let mut stops = Vec::new();
    for _ in 0..3 {
        let mut pass = Pass::until(Instant::now() + Duration::from_secs(10));
        pass.root_limit = Some(2);
        pass.resume = resume.clone();
        let plan = fixture.preview_with(&registry, &pass);
        assert!(plan.roots.is_empty(), "nothing here may expire");
        assert_eq!(plan.coverage.total(), 6);
        assert_eq!(plan.coverage.examined, 2);
        assert_eq!(plan.coverage.deferred, 4);
        let stop = plan
            .resume
            .root
            .clone()
            .expect("a bounded pass names the root it stopped after");
        assert!(
            !stops.contains(&stop),
            "a bounded pass repeated a window instead of advancing"
        );
        stops.push(stop);
        resume = plan.resume;
    }
    // Three passes of two candidates each reach all six. Without the resume
    // point every pass would examine the first two and repeat their stop.
    assert_eq!(stops.len(), 3);
}

/// Listing an area is per-root work on the storage volume, so one listing can
/// spend a pass's whole listing window. The pass still examines what it listed,
/// and the next pass lists the next area: an area past the cut is reachable.
#[test]
fn a_spent_listing_window_still_reaches_the_next_area() {
    let fixture = Fixture::new();
    let registry = ready_registry(fixture.control()).unwrap();
    let second = fixture.add_area_root();
    fs::remove_dir(&fixture.checkout).unwrap();
    assert_eq!(fixture.preview(&registry).roots.len(), 2);

    let start = Instant::now();
    let ticks = Cell::new(0_u64);
    let clock = || {
        let now = start + Duration::from_secs(ticks.get());
        ticks.set(ticks.get() + 1);
        now
    };
    let mut resume = Resume::default();
    let mut planned = Vec::new();
    for _ in 0..2 {
        let mut pass = Pass::until(start + Duration::from_secs(600));
        // One second of listing, while enumeration and examination stay open.
        pass.listing_deadline = start + Duration::from_secs(1);
        pass.clock = Some(&clock);
        pass.resume = resume.clone();
        let plan = fixture.preview_with(&registry, &pass);
        assert_eq!(
            plan.coverage.inventory,
            Some(InventoryGap::Window),
            "one area was not listed"
        );
        assert_eq!(plan.coverage.deferred, 0, "everything listed was examined");
        planned.extend(plan.roots.iter().map(|root| root.path.clone()));
        resume = plan.resume;
    }
    // Each pass listed exactly one area and moved the window on.
    assert!(
        planned.contains(&fixture.root.path),
        "the first area was missed"
    );
    assert!(
        planned.contains(&second.path),
        "the next area was never reached"
    );
}

/// A pass cut during enumeration found no candidate, but it must not claim it
/// saw every area: the plan is partial, not empty.
#[test]
fn a_cut_during_enumeration_is_never_a_complete_plan() {
    let fixture = Fixture::new();
    let registry = ready_registry(fixture.control()).unwrap();
    let spent = Instant::now();
    let clock = || spent;
    let mut pass = Pass::until(spent);
    pass.clock = Some(&clock);
    let plan = fixture.preview_with(&registry, &pass);
    assert_eq!(plan.roots, [], "a cut during enumeration names no root");
    assert_eq!(plan.coverage.examined, 0);
    assert_eq!(plan.coverage.deferred, 0);
    assert_eq!(plan.coverage.inventory, Some(InventoryGap::Window));
    assert!(!plan.coverage.complete());
    assert!(
        coverage_line(&plan.coverage).starts_with("oxide: the plan is partial"),
        "{}",
        coverage_line(&plan.coverage)
    );
}

/// A plan cut short by the apply deadline holds the listing window and resumes
/// after the last root it attempted; a plan that finished publishes its own, and
/// a cut before the first attempt restarts from the pass's own starting root.
#[test]
fn a_cut_application_holds_the_listing_window() {
    let fixture = Fixture::new();
    let registry = ready_registry(fixture.control()).unwrap();
    fixture.add_roots(3);
    // A bounded pass starts where the last one stopped and examines past it, so
    // the preview's own resume is beyond the cursor it began from.
    let mut first = Pass::until(Instant::now() + Duration::from_secs(10));
    first.root_limit = Some(1);
    let previous = fixture.preview_with(&registry, &first).resume;
    let mut second = Pass::until(Instant::now() + Duration::from_secs(10));
    second.root_limit = Some(2);
    second.resume = previous.clone();
    let planned = fixture.preview_with(&registry, &second);
    assert_ne!(planned.resume.root, previous.root, "the pass moved on");

    let attempted = planned
        .resume
        .root
        .clone()
        .expect("the pass examined roots");
    let cut = next_resume(
        &planned,
        &Applied {
            not_freed: 1,
            cut: true,
            last: Some(attempted.clone()),
        },
        &previous,
    );
    assert_eq!(
        cut.area, previous.area,
        "the window must not move past unattempted roots"
    );
    assert_eq!(cut.root, Some(attempted));

    // absent_rows can spend the whole apply window, so the cut can land before
    // the first attempt. Restarting from the pass's own starting root is the only
    // choice that re-offers every root the preview examined.
    let cut_before_anything = next_resume(
        &planned,
        &Applied {
            not_freed: 1,
            cut: true,
            last: None,
        },
        &previous,
    );
    assert_eq!(cut_before_anything.area, previous.area);
    assert_eq!(cut_before_anything.root, previous.root);
    assert_ne!(cut_before_anything.root, planned.resume.root);

    let finished = next_resume(
        &planned,
        &Applied {
            not_freed: 0,
            cut: false,
            last: None,
        },
        &previous,
    );
    assert_eq!(finished, planned.resume);
}

/// Two successive applications that each start with no time left still free two
/// roots and move the root cursor twice. Before the first-root guarantee both
/// passes cut at zero, re-offered the same prefix and freed nothing.
#[test]
fn repeated_cut_applications_advance_the_root_cursor() {
    let fixture = Fixture::new();
    fixture.add_roots(1);
    fs::remove_dir(&fixture.checkout).unwrap();
    let mut registry = ready_registry(fixture.control()).unwrap();
    let mut resume = Resume::default();
    let mut attempted = Vec::new();
    for remaining in [2, 1] {
        let mut pass = Pass::until(Instant::now() + Duration::from_secs(10));
        pass.resume = resume.clone();
        let plan = fixture.preview_with(&registry, &pass);
        assert_eq!(
            plan.roots.len(),
            remaining,
            "every remaining root is offered"
        );
        // The application starts with its window already spent, as a slow
        // absent-root scan can leave it.
        let applied = apply_plan(
            &fixture.store,
            &registry,
            &plan,
            Policy::current(7),
            Instant::now(),
            false,
        )
        .unwrap();
        let last = applied
            .last
            .clone()
            .expect("a pass that starts with no time left still attempts a root");
        if remaining == 2 {
            assert!(applied.cut, "the second planned root is deferred");
        }
        attempted.push(last);
        resume = next_resume(&plan, &applied, &pass.resume);
        registry = ready_registry(fixture.control()).unwrap();
    }
    assert_ne!(
        attempted[0], attempted[1],
        "each pass freed a different root"
    );
    assert_eq!(resume.root, Some(attempted[1].clone()));
    assert_eq!(ready_registry(fixture.control()).unwrap().rows, []);
}

/// The registry seed reads every other `*.json` in its directory as a receipt
/// stub. The cursor must not be mistaken for one when a registry is created.
#[test]
fn the_resume_cursor_is_not_read_as_a_receipt_stub() {
    let fixture = Fixture::new();
    write_cursor(
        fixture.control(),
        &Resume {
            area: None,
            root: Some(RootKey {
                path: PathBuf::from("/outputs/root-a"),
                id: "a".repeat(32),
            }),
        },
    )
    .unwrap();
    fs::remove_file(registry_dir(fixture.control()).join(REGISTRY_FILE)).unwrap();
    seed_test_registry(fixture.control()).unwrap();
    assert!(read_cursor(fixture.control()).is_some());
}

#[test]
fn the_resume_cursor_round_trips_and_ignores_a_foreign_document() {
    let fixture = Fixture::new();
    let control = fixture.control();
    assert!(read_cursor(control).is_none());
    let after = Resume {
        area: Some(AreaKey {
            parent: PathBuf::from("/Volumes/drive/oxide-outputs"),
            label: "oxide/outputs".to_owned(),
        }),
        root: Some(RootKey {
            path: PathBuf::from("/Volumes/drive/oxide-outputs/outputs-a"),
            id: "a".repeat(32),
        }),
    };
    write_cursor(control, &after).unwrap();
    assert_eq!(read_cursor(control), Some(after));
    let path = registry_dir(control).join(CURSOR_FILE);
    fs::write(
        &path,
        br#"{"version":"oxide.outputs.prune-cursor/1","resume":{"area":null,"root":null}}"#,
    )
    .unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(read_cursor(control).is_none());
}

/// The device and inode the fixture's root reports now.
fn observed_identity(fixture: &Fixture) -> (u64, u64) {
    let metadata = fs::symlink_metadata(&fixture.root.path).unwrap();
    (metadata.dev(), metadata.ino())
}

/// The row a selection records for the fixture's root, carrying the device and
/// inode the test injects, so a remount can be simulated without one.
fn recorded_row(fixture: &Fixture, root_dev: u64, root_ino: u64, volume: &str) -> Row {
    let owned = owner(&fixture.root.path, &fixture.root.id, &[]).unwrap();
    let marker = owned.marker;
    serde_json::from_value(serde_json::json!({
        "checkout_id": marker.checkout_id,
        "checkout": fixture.checkout,
        "checkout_volume_uuid": owned.checkout_uuid,
        "receipt": outputs::receipt_path_public(fixture.control(), &marker.checkout_id),
        "member": "debug",
        "root": fixture.root.path,
        "barge_id": fixture.root.id,
        "root_kind": "external",
        "volume_uuid": volume,
        "recipe": outputs::RECIPE_PUBLIC,
        "nonce": marker.nonce(),
        "generation": marker.generation(),
        "root_dev": root_dev,
        "root_ino": root_ino,
        "marker_digest": owned.digest,
        "selected": true,
        "pending": false,
    }))
    .unwrap()
}

#[test]
fn a_remounted_root_keeps_its_identity_by_volume_and_inode() {
    let fixture = Fixture::new();
    let (dev, ino) = observed_identity(&fixture);
    let volume = fixture.area.volume().spec().uuid.clone();
    let row = recorded_row(&fixture, dev + 1, ino, &volume);
    let owned = owner(&fixture.root.path, &fixture.root.id, &[&row]).unwrap();
    assert!(owned.remounted);
    assert_eq!((owned.dev, owned.ino), (dev, ino));
}

#[test]
fn a_remounted_root_on_a_different_volume_is_refused() {
    let fixture = Fixture::new();
    let (dev, ino) = observed_identity(&fixture);
    let other = "11111111-2222-3333-4444-555555555555";
    // The marker and the row both name another volume, while the root's inode
    // still answers on the fixture's volume.
    let uuid = checkout_volume_uuid(&fixture.checkout);
    write_marker_at(
        &fixture.root.path,
        &fixture.checkout,
        uuid.as_deref(),
        other,
    );
    let row = recorded_row(&fixture, dev + 1, ino, other);
    assert!(owner(&fixture.root.path, &fixture.root.id, &[&row]).is_none());
}

#[test]
fn a_remounted_root_with_a_different_inode_is_refused() {
    let fixture = Fixture::new();
    let (dev, ino) = observed_identity(&fixture);
    let volume = fixture.area.volume().spec().uuid.clone();
    let row = recorded_row(&fixture, dev + 1, ino + 1, &volume);
    assert!(owner(&fixture.root.path, &fixture.root.id, &[&row]).is_none());
}

#[test]
fn a_vanished_checkout_recorded_under_an_earlier_device_is_an_expiry_candidate() {
    let fixture = Fixture::new();
    let (dev, ino) = observed_identity(&fixture);
    let volume = fixture.area.volume().spec().uuid.clone();
    let mut registry = ready_registry(fixture.control()).unwrap();
    registry
        .rows
        .push(recorded_row(&fixture, dev + 1, ino, &volume));
    write_registry(fixture.control(), &registry).unwrap();
    fs::remove_dir(&fixture.checkout).unwrap();
    let plan = fixture.preview(&registry);
    assert_eq!(plan.roots.len(), 1);
    assert_eq!(
        plan.roots[0].expiry.as_ref().unwrap().reason,
        Reason::CheckoutGone
    );
    assert_eq!(
        apply_plan(
            &fixture.store,
            &registry,
            &plan,
            Policy::current(7),
            Instant::now() + SNAPSHOT_TIME,
            false
        )
        .unwrap()
        .not_freed,
        0
    );
    assert!(!fixture.root.path.exists());
}

#[test]
fn a_remounted_identity_is_recorded_under_the_writer_lock() {
    let fixture = Fixture::new();
    let (dev, ino) = observed_identity(&fixture);
    let volume = fixture.area.volume().spec().uuid.clone();
    let mut registry = ready_registry(fixture.control()).unwrap();
    registry
        .rows
        .push(recorded_row(&fixture, dev + 1, ino, &volume));
    write_registry(fixture.control(), &registry).unwrap();
    // The live root is kept, but its identity is re-established and listed.
    let plan = fixture.preview(&registry);
    assert_eq!(plan.roots, []);
    assert_eq!(plan.remounted, vec![fixture.root.path.clone()]);
    assert_eq!(
        apply_plan(
            &fixture.store,
            &registry,
            &plan,
            Policy::current(7),
            Instant::now() + SNAPSHOT_TIME,
            false
        )
        .unwrap()
        .not_freed,
        0
    );
    let refreshed = ready_registry(fixture.control()).unwrap();
    assert_eq!(refreshed.rows[0].root_dev, Some(dev));
    // The recorded device matches now, so a later pass needs no remount.
    assert_eq!(fixture.preview(&refreshed).remounted, Vec::<PathBuf>::new());
}
