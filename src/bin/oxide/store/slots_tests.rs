//! `oxide clean --slots` against real ledger slots in a fixture pool. Every
//! fixture lives under the task's test scratch, never the live pool.

use super::slots::SlotClean;
use super::tests::{hold_slot_barge_externally, lease_as, lease_fixture, trusted_content_origin};
use super::*;
use crate::freshness::Built;
use crate::identity::SlotKey;
use std::fs;
use std::path::PathBuf;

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
    let plan = store.retire_sole_use_slots(&a, true).unwrap();
    assert_eq!(
        plan.retired
            .iter()
            .map(|r| r.slot_id.as_str())
            .collect::<Vec<_>>(),
        [slot_a.as_str()]
    );
    assert!(kept_reason(&plan, &slot_b).contains("another checkout"));
    assert_eq!(ledger_ids(&store).len(), 2, "dry run removed a slot");

    let clean = store.retire_sole_use_slots(&a, false).unwrap();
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

    let clean = store.retire_sole_use_slots(&a, false).unwrap();
    assert_eq!(
        retired_ids(&clean),
        Vec::<&str>::new(),
        "retired a slot B used: {clean:?}"
    );
    assert!(kept_reason(&clean, &slot_a).contains("another checkout"));
    assert_eq!(ledger_ids(&store), [slot_a]);
}

#[test]
fn a_held_slot_is_kept_and_its_lease_survives() {
    let (root, store, key) = lease_fixture("slots-held");
    let a = checkout_dir(&root, "a");
    let slot_a = build_in(&store, &key, &a, false, Some(trusted_content_origin(&a)));

    let lease = lease_as(&store, &key_for(&key, &a), true).expect("hold A's slot");
    assert_eq!(lease.slot_id, slot_a);
    let clean = store.retire_sole_use_slots(&a, false).unwrap();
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
    let refused = store.retire_sole_use_slots(&a, false).unwrap();
    assert_eq!(retired_ids(&refused), Vec::<&str>::new());
    assert!(
        kept_reason(&refused, &slot_a).contains("Barge hold"),
        "{refused:?}"
    );
    assert_eq!(ledger_ids(&store), [slot_a]);

    drop(hold);
    let retired = store.retire_sole_use_slots(&a, false).unwrap();
    assert_eq!(retired.retired.len(), 1);
    assert_eq!(ledger_ids(&store), Vec::<String>::new());
}

#[test]
fn a_slot_without_a_trusted_origin_is_kept_not_guessed() {
    let (root, store, key) = lease_fixture("slots-untrusted");
    let a = checkout_dir(&root, "a");
    let slot_a = build_in(&store, &key, &a, false, None);

    let clean = store.retire_sole_use_slots(&a, false).unwrap();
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

    let clean = store.retire_sole_use_slots(&a, false).unwrap();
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

    let clean = store.retire_sole_use_slots(&a, false).unwrap();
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

    let error = store.retire_sole_use_slots(&a, false).unwrap_err();
    assert!(error.contains("a clean is running"), "{error}");
    assert_eq!(ledger_ids(&store), [slot_a]);
}
