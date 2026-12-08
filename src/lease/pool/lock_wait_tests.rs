//! Pool-lock wait tests: bounds, deadlines and the release-walk limit.

use super::lock::{lock_pool_until, pool_lock_deadline, POOL_LOCK_BOUND_SECONDS};
use super::*;
use crate::lease::tests::Fixture;

#[test]
fn a_pool_lock_wait_ends_at_its_bound_and_names_what_it_waited_on() {
    let fixture = Fixture::new("pool-lock-bound");
    let pool = fixture.dir("pool");
    let holder = lock_pool(&pool, LockPhase::Accounting).unwrap();
    let started = Instant::now();
    let text = lock_refusal(&pool);
    assert!(
        text.contains(&format!("oxide pid {}", std::process::id())),
        "{text}"
    );
    assert!(text.contains("phase Accounting"), "{text}");
    assert!(text.contains("acquired at Unix time"), "{text}");
    assert!(!text.contains("stale"), "{text}");
    assert!(started.elapsed() < Duration::from_secs(10));
    drop(holder);
    assert_eq!(fs::metadata(pool.join(LOCK_NAME)).unwrap().len(), 0);
    assert!(lock_pool(&pool, LockPhase::Accounting).is_ok());
}

#[test]
fn stale_missing_and_torn_holder_records_are_diagnostic_only() {
    let fixture = Fixture::new("pool-lock-stale");
    let pool = fixture.dir("pool");
    drop(lock_pool(&pool, LockPhase::Initialize).unwrap());
    let path = pool.join(LOCK_NAME);
    let older_binary = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    older_binary.try_lock().unwrap();
    assert!(lock_refusal(&pool).contains("holder unknown"));

    fs::write(
        &path,
        br#"{"pid":2147483647,"phase":"release","acquired_ms":1234,"pin":null}"#,
    )
    .unwrap();
    let text = lock_refusal(&pool);
    assert!(
        text.contains("oxide pid 2147483647, phase Release, acquired at Unix time 1.234"),
        "{text}"
    );
    assert!(
        text.contains("stale record: PID is gone; current holder unknown"),
        "{text}"
    );

    fs::write(
        &path,
        br#"{"pid":2147483647,"phase":"release","acquired_ms":"#,
    )
    .unwrap();
    assert!(lock_refusal(&pool).contains("holder unknown"));
    drop(older_binary);
    assert!(lock_pool(&pool, LockPhase::Accounting).is_ok());
    assert_eq!(fs::metadata(path).unwrap().len(), 0);
}

fn lock_refusal(pool: &Path) -> String {
    let started = Instant::now();
    let (deadline, bound) = (
        started + Duration::from_millis(60),
        "the pool-lock bound was reached",
    );
    let refusal = lock_pool_until(pool, LockPhase::Release, true, false, deadline, bound)
        .map(|_| ())
        .unwrap_err();
    assert!(matches!(refusal, LeaseError::PoolLockTimeout(_)));
    let text = refusal.to_string();
    assert!(
        text.starts_with("gave up waiting for the pool lock after "),
        "{text}"
    );
    assert!(text.contains("the pool-lock bound was reached"), "{text}");
    text
}

#[test]
fn the_release_walk_bound_stays_well_below_a_pool_lock_wait() {
    const {
        assert!(
            RELEASE_WALK_MAX_ELAPSED_MS * 10 <= POOL_LOCK_BOUND_SECONDS * 1000,
            "a release's one walk must not be able to approach the lock-wait bound"
        );
    }
}

#[test]
fn the_admission_window_bounds_a_pool_lock_wait_when_it_is_nearer() {
    crate::lease::set_admission_deadline(Some(Instant::now() + Duration::from_secs(30)));
    let (deadline, bound) = pool_lock_deadline(Instant::now());
    assert_eq!(bound, "the admission budget expired");
    assert!(deadline <= Instant::now() + Duration::from_secs(30));
    crate::lease::set_admission_deadline(None);
    let (deadline, bound) = pool_lock_deadline(Instant::now());
    assert_eq!(bound, "the pool-lock bound was reached");
    assert!(deadline > Instant::now() + Duration::from_secs(100));
    // A window that has already closed (a release after a long build)
    // does not refuse the wait: it gets the default bound.
    crate::lease::set_admission_deadline(Some(
        Instant::now().checked_sub(Duration::from_secs(1)).unwrap(),
    ));
    let (deadline, bound) = pool_lock_deadline(Instant::now());
    assert_eq!(bound, "the pool-lock bound was reached");
    assert!(deadline > Instant::now() + Duration::from_secs(100));
    crate::lease::set_admission_deadline(None);
}
