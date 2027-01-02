//! Convergence of a slot too large for one pass to walk.

use super::*;

const GENERATIONS: u64 = 18;
const BUILD_GAP: Duration = Duration::from_secs(600);
const WRITTEN_AFTER: Duration = Duration::from_secs(5);

/// A slot left by one build in each of 18 checkouts: a few packages with a unit
/// from every build, and many with only two.
struct LargeSlot {
    /// Each identity's units, oldest build first.
    groups: Vec<Vec<PathBuf>>,
}

impl LargeSlot {
    /// Write the units and the record that bounded releases leave behind: a
    /// build stamped only the third of its units its own walk reached.
    fn write(store: &Store, held: &Lease, busy: usize, small: usize) -> Self {
        let oldest = SystemTime::now() - BUILD_GAP * u32::try_from(GENERATIONS + 6).unwrap();
        let started = |build: u64| oldest + BUILD_GAP * u32::try_from(build).unwrap();
        let builds_of = |index| {
            if index < busy {
                0..GENERATIONS
            } else {
                GENERATIONS - 2..GENERATIONS
            }
        };
        let hash_of =
            |build, features| format!("{:016x}", (build * 7 % GENERATIONS) * 2 + features);
        std::thread::scope(|scope| {
            for worker in 0..4 {
                scope.spawn(move || {
                    for index in (worker..busy + small).step_by(4) {
                        for (build, features) in
                            builds_of(index).flat_map(|build| [(build, 0), (build, 1)])
                        {
                            let written = started(build) + WRITTEN_AFTER;
                            let hash = hash_of(build, features);
                            write_armed(&held.build_dir, index, &hash, features, written);
                        }
                    }
                });
            }
        });
        let mut units = BTreeMap::new();
        let mut groups = Vec::new();
        for index in 0..busy + small {
            let package = format!("pkg{index:04}");
            let builds = builds_of(index);
            for features in 0..2_u64 {
                let mut group = Vec::new();
                for build in builds.clone() {
                    let hash = hash_of(build, features);
                    let path = held
                        .build_dir
                        .join("debug/build")
                        .join(&package)
                        .join(&hash);
                    let written = started(build) + WRITTEN_AFTER;
                    note_armed(&path, written);
                    let written = system_time_ms(written);
                    let key = format!("debug/{package}/{hash}");
                    let stamped = (index as u64 + build).is_multiple_of(3);
                    units.insert(
                        key,
                        UnitActivityEntry {
                            last_active_ms: written,
                            observed_mtime_ms: written,
                            identity: Some(identity_of(held, &package, &hash)),
                            seen_build: stamped.then(|| SeenBuild {
                                sequence: build + 1,
                                started_ms: system_time_ms(started(build)),
                                through_ms: written + 1_000,
                                wrote_unit: false,
                            }),
                        },
                    );
                    group.push(path);
                }
                groups.push(group);
            }
        }
        let doc = UnitActivityFile {
            version: 4,
            store_id: held.store_id.clone(),
            slot_id: held.slot_id.clone(),
            incarnation: held.incarnation.clone(),
            updated_ms: system_time_ms(started(GENERATIONS)),
            tracking_since_ms: Some(system_time_ms(oldest)),
            closeout_sequence: GENERATIONS,
            cursor: Some(Position {
                member: "debug".to_owned(),
                package: format!("pkg{:04}", busy + small / 2),
                unit: "0000000000000000".to_owned(),
            }),
            build_windows: Vec::new(),
            priority_packages: Vec::new(),
            units,
        };
        write_activity_file(&store.control().join(UNITS_DIR), held, &doc).unwrap();
        Self { groups }
    }

    fn surplus(&self) -> usize {
        self.groups
            .iter()
            .map(|group| {
                let left = group.iter().filter(|unit| unit.exists()).count();
                left - GENERATIONS_TO_KEEP
            })
            .sum()
    }

    /// The units a build in the newest checkout reads.
    fn read_newest(&self, at: SystemTime) {
        for group in &self.groups {
            read_unit(group.last().unwrap(), at);
        }
    }
}

/// Leave a unit as an earlier release did: written at `mtime`, unread since.
fn write_armed(build: &Path, index: usize, hash: &str, features: u64, mtime: SystemTime) {
    let package = format!("pkg{index:04}");
    let unit = write_unit(build, "debug", &package, hash, b"unit");
    let fingerprint = String::from_utf8_lossy(TEST_FINGERPRINT).replacen(
        r#""features": "[]""#,
        &format!(r#""features": "{features}""#),
        1,
    );
    fs::write(
        unit.join(format!("fingerprint/lib-{package}.json")),
        fingerprint,
    )
    .unwrap();
    backdate_tree(&unit, mtime - Duration::from_secs(1), mtime);
}

/// The simulated access times are per thread, so the test's own thread sets them.
fn note_armed(unit: &Path, mtime: SystemTime) {
    for dir in ["fingerprint", "out"] {
        for entry in fs::read_dir(unit.join(dir)).unwrap() {
            let meta = entry.unwrap().metadata().unwrap();
            seam::note_armed(meta.dev(), meta.ino(), mtime - Duration::from_secs(1));
        }
    }
}

fn read_unit(unit: &Path, at: SystemTime) {
    let package = unit.parent().unwrap().file_name().unwrap();
    seam::simulate_read(
        &unit.join(format!("fingerprint/lib-{}", package.to_str().unwrap())),
        at,
    );
}

fn identity_of(held: &Lease, package: &str, hash: &str) -> String {
    let euid = crate::process::effective_uid();
    let mut budget = WalkBudget::new(unbounded_walk_limits());
    let path = held.build_dir.join("debug/build").join(package);
    let (fd, dev) = open_verified_dir(&path, euid).unwrap();
    let name = CString::new(hash).unwrap();
    let unit = inspect_v2_unit(&fd, &name, dev, euid, &mut budget, SystemTime::now()).unwrap();
    retention::identity(&unit, hash, dev, euid, &mut budget).unwrap()
}

/// One warm build in the newest checkout. Unit bounds stand in for deadlines:
/// the walk before Cargo reaches 300 units, about what 100 ms covers.
fn release_once(store: &Store, key: &SlotKey, build: impl FnOnce()) {
    let limits = |max_units| Limits {
        max_units,
        ..unbounded_walk_limits()
    };
    release_within(store, key, limits(300), limits(600), build);
}

fn release_within(
    store: &Store,
    key: &SlotKey,
    before: Limits,
    after: Limits,
    build: impl FnOnce(),
) {
    let held = acquire_slot(store, key);
    let session = prepare_inner(&held.build_dir, Some((&held, store.control())), before);
    build();
    let _ = finish_with(&held, store.control(), session, after);
    store.release(held, None).unwrap();
}

#[test]
fn a_large_slot_reaches_two_generations_within_five_releases() {
    let _seam = seam::scope();
    let (root, store, key) = private_lease_fixture();
    let held = warm_lease(&store, &key);
    // 4,680 units, 960 of them surplus.
    let slot = LargeSlot::write(&store, &held, 30, 900);
    store.release(held, None).unwrap();
    assert_eq!(slot.surplus(), 960);

    let in_use = &slot.groups[0][0];
    let unsafe_unit = &slot.groups[1][0];
    symlink(root.as_path(), unsafe_unit.join("out/link")).unwrap();
    for _ in 0..5 {
        release_once(&store, &key, || {
            slot.read_newest(SystemTime::now());
            read_unit(in_use, SystemTime::now());
        });
    }

    assert_eq!(slot.surplus(), 2, "only the two protected units remain");
    assert!(in_use.exists(), "read by every build");
    assert!(unsafe_unit.exists(), "holds a symlink");
    for group in &slot.groups {
        assert!(group[group.len() - 2..].iter().all(|unit| unit.exists()));
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn an_identity_too_large_for_one_release_shrinks_on_every_release() {
    let _seam = seam::scope();
    let (root, store, key) = private_lease_fixture();
    let held = warm_lease(&store, &key);
    let slot = LargeSlot::write(&store, &held, 1, 40);
    store.release(held, None).unwrap();
    // The walk covers two units a release, so it never wraps round to the busy
    // package here. The entries left cannot inspect one whole identity.
    let before = Limits {
        max_units: 2,
        ..unbounded_walk_limits()
    };
    let after = Limits {
        max_entries: 200,
        ..unbounded_walk_limits()
    };
    // One candidate that always fails must not hold back those behind it.
    let unsafe_unit = &slot.groups[0][0];
    symlink(root.as_path(), unsafe_unit.join("out/link")).unwrap();

    let mut releases = 0;
    while slot.surplus() > 1 {
        let left = slot.surplus();
        release_within(&store, &key, before, after, || {
            slot.read_newest(SystemTime::now());
        });
        assert!(slot.surplus() < left, "no progress with {left} left");
        releases += 1;
    }
    assert!(releases > 2, "the budget must not fit an identity");
    assert!(unsafe_unit.exists(), "holds a symlink");
    for group in &slot.groups {
        assert!(group[group.len() - 2..].iter().all(|unit| unit.exists()));
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn backlog_trimming_counts_reads_the_walk_did_not_reach() {
    let _seam = seam::scope();
    let (root, store, key) = private_lease_fixture();
    let held = warm_lease(&store, &key);
    // The recorded cursor is past the only package with a surplus.
    let slot = LargeSlot::write(&store, &held, 1, 4);
    store.release(held, None).unwrap();
    let [both_read, output_read] = &slot.groups[..2] else {
        panic!("one busy package has two identities");
    };
    release_once(&store, &key, || {
        let now = SystemTime::now();
        read_unit(&both_read[17], now);
        read_unit(&both_read[16], now);
        let output = fs::read_dir(output_read[3].join("out")).unwrap().next();
        seam::simulate_read(&output.unwrap().unwrap().path(), now);
    });

    let kept = |group: &[PathBuf]| -> Vec<usize> {
        (0..group.len()).filter(|&i| group[i].exists()).collect()
    };
    // The two newest units now share this build's generation, so the next
    // older one is the second generation.
    assert_eq!(kept(both_read), [15, 16, 17]);
    assert_eq!(kept(output_read), [3, 16, 17]);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_late_package_trims_large_new_generations_while_the_cursor_is_elsewhere() {
    let _seam = seam::scope();
    let (root, store, key) = private_lease_fixture();
    let held = warm_lease(&store, &key);
    let old = SystemTime::now() - BUILD_GAP * 12;
    for index in 0..96 {
        for hash in 0..4 {
            write_armed(&held.build_dir, index, &format!("{hash:016x}"), 0, old);
        }
    }
    store.release(held, None).unwrap();

    let before = Limits {
        max_units: 16,
        ..unbounded_walk_limits()
    };
    let after = Limits {
        max_units: 64,
        ..unbounded_walk_limits()
    };
    let mut units = Vec::new();
    for n in 0..6 {
        let held = acquire_slot(&store, &key);
        let session = prepare_inner(&held.build_dir, Some((&held, store.control())), before);
        let started = old + BUILD_GAP * (n + 1);
        let written = started + WRITTEN_AFTER;
        let hash = format!("{n:016x}");
        let unit = write_unit(&held.build_dir, "debug", "pkg9999", &hash, b"rmeta");
        replace_with_executable(&unit, "pkg9999", &hash);
        let exe = unit.join("out").join(format!("pkg9999-{hash}"));
        fs::write(&exe, vec![0_u8; 4 * 1024 * 1024]).unwrap();
        backdate_tree(&unit, written, written);
        set_times(unit.parent().unwrap(), written, written);
        units.push(unit);
        let report = finish_inner(
            &held,
            store.control(),
            session,
            after,
            Some(ClosedBuild {
                started,
                ended: written + WRITTEN_AFTER,
            }),
        );
        let doc = activity_record(&store, &held);
        assert!(doc.cursor.unwrap().package.as_str() < "pkg9999");
        assert!(doc.units[&format!("debug/pkg9999/{hash}")]
            .seen_build
            .is_some());
        assert!(report.stopped_by_bound);
        assert_eq!(
            units.iter().filter(|unit| unit.exists()).count(),
            units.len().min(2)
        );
        assert!(units.iter().rev().take(2).all(|unit| unit.exists()));
        store.release(held, None).unwrap();
    }
    // A fresh read in that late package does not change its directory. The
    // next pre-arm pass supplies the fingerprint probe for this release.
    let held = acquire_slot(&store, &key);
    let session = prepare_inner(&held.build_dir, Some((&held, store.control())), before);
    let started = old + BUILD_GAP * 7;
    let read = started + WRITTEN_AFTER;
    seam::simulate_read(&units.last().unwrap().join("fingerprint/bin-pkg9999"), read);
    let _ = finish_inner(
        &held,
        store.control(),
        session,
        after,
        Some(ClosedBuild {
            started,
            ended: read + WRITTEN_AFTER,
        }),
    );
    let record = activity_record(&store, &held);
    assert!(record.cursor.unwrap().package.as_str() < "pkg9999");
    let current = &record.units["debug/pkg9999/0000000000000005"];
    assert_eq!(
        current.seen_build.unwrap().sequence,
        record.closeout_sequence
    );
    store.release(held, None).unwrap();
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn writes_from_failed_and_unobserved_builds_supply_generations_later() {
    let _seam = seam::scope();
    let (root, store, key) = private_lease_fixture();
    let held = warm_lease(&store, &key);
    let old = SystemTime::now() - BUILD_GAP * 8;
    let units_dir = store.control().join(UNITS_DIR);
    persist_pre_arm_activity(
        &held,
        store.control(),
        &[],
        process::effective_uid(),
        system_time_ms(old + WRITTEN_AFTER),
    )
    .unwrap();
    let first = write_unit(
        &held.build_dir,
        "debug",
        "shared",
        "0000000000000000",
        b"old",
    );
    backdate_tree(&first, old, old);
    let limits = unbounded_walk_limits();

    let mut keepers = Vec::new();
    for n in 1..=2 {
        let session = prepare_inner(&held.build_dir, Some((&held, store.control())), limits);
        let started = old + BUILD_GAP * n;
        let written = started + WRITTEN_AFTER;
        let build = ClosedBuild {
            started,
            ended: written + WRITTEN_AFTER,
        };
        let unit = write_unit(
            &held.build_dir,
            "debug",
            "shared",
            &format!("{n:016x}"),
            b"new",
        );
        backdate_tree(&unit, written, written);
        if n == 1 {
            let failed = finish(&held, store.control(), session, false, None, Some(build));
            assert_eq!(failed.pruned_units, 0);
            read_unit(&unit, build.ended + Duration::from_secs(10));
        } else {
            let exhausted = Limits {
                max_units: 0,
                ..limits
            };
            assert!(
                finish_inner(&held, store.control(), session, exhausted, Some(build))
                    .stopped_by_bound
            );
        }
        let record = read_activity_file(&units_dir, &held, process::effective_uid()).unwrap();
        assert_eq!(record.build_windows.len(), n as usize);
        assert!(!record.units.contains_key(&format!("debug/shared/{n:016x}")));
        keepers.push(unit);
    }
    let session = prepare_inner(&held.build_dir, Some((&held, store.control())), limits);
    let report = finish_with(&held, store.control(), session, limits);
    assert_eq!(report.pruned_units, 1);
    assert!(!first.exists());
    assert!(keepers.iter().all(|unit| unit.exists()));
    let doc = activity_record(&store, &held);
    let keeper = &doc.units["debug/shared/0000000000000001"];
    assert_eq!(keeper.seen_build.unwrap().sequence, 1);
    assert!(keeper.last_active_ms > keeper.seen_build.unwrap().through_ms);
    store.release(held, None).unwrap();
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn alternating_worktrees_keep_their_old_units_warm() {
    let _seam = seam::scope();
    let (root, store, key) = private_lease_fixture();
    let held = warm_lease(&store, &key);
    let slot = LargeSlot::write(&store, &held, 1, 40);
    store.release(held, None).unwrap();
    let active = [&slot.groups[0][16], &slot.groups[0][0]];
    // The second worktree has just used the oldest unit. Its recent read
    // stays protective even if it was outside a recorded build.
    read_unit(active[1], SystemTime::now());
    let started = SystemTime::now() + Duration::from_secs(10);
    for n in 0..7 {
        let held = acquire_slot(&store, &key);
        let session = prepare_inner(
            &held.build_dir,
            Some((&held, store.control())),
            Limits {
                max_units: 16,
                ..unbounded_walk_limits()
            },
        );
        let started = started + BUILD_GAP * n;
        let read = started + WRITTEN_AFTER;
        read_unit(active[(n % 2) as usize], read);
        let _ = finish_inner(
            &held,
            store.control(),
            session,
            unbounded_walk_limits(),
            Some(ClosedBuild {
                started,
                ended: read + WRITTEN_AFTER,
            }),
        );
        assert!(active.iter().all(|unit| unit.exists()), "release {n}");
        store.release(held, None).unwrap();
    }
    assert_eq!(
        slot.groups[0].iter().filter(|unit| unit.exists()).count(),
        2
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn only_activity_inside_a_recorded_build_is_attributed_to_it() {
    let build = |sequence, started_ms, through_ms| SeenBuild {
        sequence,
        started_ms,
        through_ms,
        wrote_unit: false,
    };
    let entry = |last_active_ms, seen_build| UnitActivityEntry {
        last_active_ms,
        observed_mtime_ms: 1,
        identity: None,
        seen_build,
    };
    let builds = BuildWindows::new(&[
        BuildWindow {
            stamp: build(1, 100, 200),
            reads: true,
        },
        BuildWindow {
            stamp: build(2, 300, 400),
            reads: true,
        },
        BuildWindow {
            stamp: build(3, 500, 700),
            reads: false,
        },
    ]);
    let sequence = |active, seen| {
        let mut entry = entry(active, seen);
        builds.attribute(&mut entry);
        entry.cohort(None).map(|cohort| match cohort {
            Cohort::Build { sequence, .. } => sequence,
            Cohort::LegacyWrite(_) => panic!("no legacy writes here"),
        })
    };
    assert_eq!(sequence(199, None), Some(1));
    assert_eq!(sequence(301, Some(build(1, 100, 200))), Some(2));
    assert_eq!(sequence(600, None), None);
    // Reads in failed or unrecorded builds do not supply evidence.
    assert_eq!(sequence(250, None), None);
    assert_eq!(sequence(450, Some(build(1, 100, 200))), None);
    assert_eq!(sequence(50, None), None);
}
