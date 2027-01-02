use super::super::tests::{init_lease_fixture, lease_as, permit_snapshot, trusted_content_origin};
use super::*;
use crate::test_fixture::TempDir;

fn peer(key: &SlotKey, name: &str) -> SlotKey {
    let checkout = key.checkout.with_file_name(name);
    fs::create_dir(&checkout).unwrap();
    SlotKey {
        checkout,
        identity: key.identity.clone(),
        compatibility: key.compatibility.clone(),
        graph: None,
        checkout_artifacts: None,
    }
}

fn acquire(
    store: &Store,
    key: &SlotKey,
    share: bool,
    excluded: &BTreeSet<u64>,
    retry: Option<RetryTicket>,
) -> Acquired {
    store
        .acquire_excluding(
            key,
            Profile::Quick,
            share,
            excluded,
            None,
            &mut WaitAccounting::default(),
            Admission::Independent(retry),
        )
        .unwrap()
}

fn granted(acquired: Acquired) -> Lease {
    let Acquired::Lease(lease) = acquired else {
        panic!("expected a slot grant");
    };
    lease
}

fn seed(store: &Store, key: &SlotKey, shared: bool) {
    let held = lease_as(store, key, false).unwrap();
    store
        .release(held, shared.then(|| trusted_content_origin(&key.checkout)))
        .unwrap();
}

fn waiter(store: &Store) -> RetryTicket {
    let (id, lock) = store.register_ticket().unwrap();
    RetryTicket { id, lock }
}

fn assert_queue(store: &Store, active: usize, ids: &[u64]) {
    let (count, state) = permit_snapshot(store);
    assert_eq!(count, active);
    assert!(count <= store.max_active);
    assert_eq!(
        state
            .tickets
            .into_iter()
            .map(|ticket| ticket.id)
            .collect::<Vec<_>>(),
        ids
    );
}

#[test]
fn freshness_refusals_keep_fifo_for_queued_and_direct_claims() {
    for (queued, share) in [(true, false), (true, true), (false, false), (false, true)] {
        let root = TempDir::new("refusal-fifo").unwrap();
        let (store, key) = init_lease_fixture(root.path(), 512 << 20, 1);
        let later_key = peer(&key, "later");
        let mut excluded = BTreeSet::new();
        let refusals = if share {
            seed(&store, &peer(&key, "donor-a"), true);
            seed(&store, &peer(&key, "donor-b"), true);
            2
        } else {
            seed(&store, &key, false);
            1
        };

        let (mut held, later, tail) = if queued {
            let occupying = lease_as(&store, &later_key, false).unwrap();
            let first = waiter(&store);
            let later = waiter(&store);
            let tail = waiter(&store);
            assert_queue(&store, 1, &[first.id, later.id, tail.id]);
            assert!(matches!(
                store.poll_host(first.id, &key),
                Ok(Err(Wait::HostLimit(1)))
            ));
            let first_id = first.id;
            store.release(occupying, None).unwrap();
            let held = granted(acquire(&store, &key, share, &excluded, Some(first)));
            assert_eq!(held.retry_ticket.as_ref().unwrap().id, first_id);
            (held, later, tail)
        } else {
            assert_queue(&store, 0, &[]);
            let holder_id = store.load().unwrap().next_id;
            let held = granted(acquire(&store, &key, share, &excluded, None));
            assert_eq!(held.retry_ticket.as_ref().unwrap().id, holder_id);
            (held, waiter(&store), waiter(&store))
        };
        let place = held.retry_ticket.as_ref().unwrap().id;
        for _ in 0..refusals {
            assert_eq!(held.shared_from.is_some(), share);
            assert!(held.reused);
            assert!(
                excluded.insert(held.record_id()),
                "a refused slot was offered again"
            );
            assert_queue(&store, 1, &[place, later.id, tail.id]);
            assert!(store.is_ticket_blocked(place).unwrap());
            assert!(matches!(
                store.poll_host(later.id, &later_key),
                Ok(Err(Wait::HostLimit(1)))
            ));

            let retry = store.refuse_for_retry(held, true).unwrap().unwrap();
            assert_eq!(retry.id, place);
            assert_queue(&store, 0, &[place, later.id, tail.id]);
            assert!(matches!(
                store.poll_host(later.id, &later_key),
                Ok(Err(Wait::Queue(2)))
            ));
            held = granted(acquire(&store, &key, share, &excluded, Some(retry)));
        }
        assert!(!held.reused);
        assert_queue(&store, 1, &[later.id, tail.id]);
        assert!(matches!(
            store.poll_host(later.id, &later_key),
            Ok(Err(Wait::HostLimit(1)))
        ));
        store.release(held, None).unwrap();
        assert!(matches!(
            store.poll_host(tail.id, &later_key),
            Ok(Err(Wait::Queue(2)))
        ));
        let next = store.poll_host(later.id, &later_key).unwrap().unwrap();
        assert_queue(&store, 1, &[tail.id]);
        store.release(next, None).unwrap();
    }
}

#[test]
fn a_retry_waiting_for_the_package_cache_yields_and_keeps_its_ticket() {
    use crate::cache_wait::CacheWait;
    use crate::cargo_lock::{wait_before_lease, PreLeaseOutcome};

    let root = TempDir::new("refusal-cache").unwrap();
    let (store, key) = init_lease_fixture(root.path(), 512 << 20, 1);
    seed(&store, &key, false);
    let held = granted(acquire(&store, &key, false, &BTreeSet::new(), None));
    let retry = store.refuse_for_retry(held, true).unwrap().unwrap();
    let later_key = peer(&key, "later");
    let later = waiter(&store);
    let lock_path = root.path().join(".package-cache");
    let cache = File::create(&lock_path).unwrap();
    cache.lock().unwrap();
    let outcome = wait_before_lease(
        &lock_path,
        &mut CacheWait::new(None),
        || None,
        || {
            store.set_retry_blocked(&retry, true)?;
            assert_queue(&store, 0, &[retry.id, later.id]);
            let next = store.poll_host(later.id, &later_key)?.unwrap();
            assert_queue(&store, 1, &[retry.id]);
            store.release(next, None)?;
            cache.unlock().unwrap();
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(outcome, PreLeaseOutcome::Clear);
    let tail = waiter(&store);
    let held = granted(acquire(&store, &key, false, &BTreeSet::new(), Some(retry)));
    assert_queue(&store, 1, &[tail.id]);
    assert!(matches!(
        store.poll_host(tail.id, &later_key),
        Ok(Err(Wait::HostLimit(1)))
    ));
    store.release(held, None).unwrap();
}

#[test]
fn cancelling_or_expiring_after_a_refusal_leaves_the_queue_moving() {
    for expires in [false, true] {
        let root = TempDir::new("refusal-abandon").unwrap();
        let (store, key) = init_lease_fixture(root.path(), 512 << 20, 1);
        seed(&store, &key, false);
        let held = granted(acquire(&store, &key, false, &BTreeSet::new(), None));
        let retry = store.refuse_for_retry(held, true).unwrap().unwrap();
        let later_key = peer(&key, "later");
        let later = waiter(&store);
        assert!(matches!(
            store.poll_host(later.id, &later_key),
            Ok(Err(Wait::Queue(2)))
        ));
        if expires {
            crate::budget::install(crate::budget::Options {
                admission: Some(Duration::ZERO),
                ..crate::budget::Options::default()
            })
            .unwrap();
            let outcome = acquire(&store, &key, false, &BTreeSet::new(), Some(retry));
            crate::budget::clear();
            assert!(matches!(outcome, Acquired::AdmissionExpired));
        } else {
            // The non-grant signal path drops the retry guard as it unwinds.
            drop(retry);
        }
        let next = store.poll_host(later.id, &later_key).unwrap().unwrap();
        assert_queue(&store, 1, &[]);
        store.release(next, None).unwrap();
    }
}

#[test]
fn process_death_reaps_the_place_of_a_refused_command() {
    use std::io::Read as _;
    use std::process::{Command, Stdio};

    let root = TempDir::new("refusal-kill").unwrap();
    let (store, key) = init_lease_fixture(root.path(), 512 << 20, 1);
    seed(&store, &key, false);
    let held = granted(acquire(&store, &key, false, &BTreeSet::new(), None));
    let retry = store.refuse_for_retry(held, true).unwrap().unwrap();
    let later_key = peer(&key, "later");
    let later = waiter(&store);
    // Give the child's stdin the actual waiter descriptor. Its readiness
    // byte proves it took custody, and SIGKILL closes it without Rust drop.
    let mut owner = Command::new("sh")
        .args(["-c", "printf x; exec sleep 30"])
        .stdin(Stdio::from(retry.lock))
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut ready = [0];
    let ready_result = owner.stdout.take().unwrap().read_exact(&mut ready);
    let waiting = store.poll_host(later.id, &later_key);
    owner.kill().unwrap();
    assert!(!owner.wait().unwrap().success());
    ready_result.unwrap();
    assert_eq!(ready, [b'x']);
    assert!(matches!(waiting, Ok(Err(Wait::Queue(2)))));
    let next = store.poll_host(later.id, &later_key).unwrap().unwrap();
    assert_queue(&store, 1, &[]);
    store.release(next, None).unwrap();
}
