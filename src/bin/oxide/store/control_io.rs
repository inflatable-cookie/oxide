//! The control directory's owner-only files, pool creation and admission lock.
//!
//! Every path here refuses a symlink, a foreign owner and a group- or
//! world-readable mode. `admission.lock` is the pool's single writer gate: the
//! holder is the only writer of `state.json`, and a contender either takes it
//! or is refused with the precise reason, never a silent "no lock".

use super::{
    parse_state, prepare_pool, Backend, LedgerView, PathBuf, State, HOST_RESERVE_BYTES,
    MANAGED_NAME, MAX_STATE_BYTES,
};
#[cfg(test)]
use super::{Holder, Phase, Record, Store};
use oxide_storage::disk_sync;
use oxide_storage::lease::managed::{init_budget_pool, snapshot};
use oxide_storage::lease::{check_control_writer, fence_admission_writer, LeaseError};
use oxide_storage::timing::AdmissionLock;
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Caller-available bytes of the filesystem holding the new pool's parent.
/// Debug builds accept a scoped injected reading so the fixture proof reaches
/// the refusal path, capacity diagnostic included, without consuming the
/// host's free space; release builds always sample the filesystem.
pub(super) fn free_bytes_for_creation(parent: &Path) -> Option<u64> {
    #[cfg(debug_assertions)]
    if let Some(injected) = std::env::var("OXIDE_TEST_POOL_FREE_BYTES")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
    {
        return Some(injected);
    }
    #[cfg(all(debug_assertions, feature = "test-fixture-pools"))]
    if fixture_pool_parent(parent) {
        return Some(HOST_RESERVE_BYTES);
    }
    statfs(parent).and_then(|sample| {
        #[cfg(target_os = "macos")]
        let block = u64::from(sample.f_bsize);
        #[cfg(not(target_os = "macos"))]
        let block = u64::try_from(sample.f_bsize).ok()?;
        sample.f_bavail.checked_mul(block)
    })
}

// This code is absent from ordinary builds. The test-only feature is enabled
// by the suite, and the root is supplied by its isolated fixture harness.
#[cfg(all(debug_assertions, feature = "test-fixture-pools"))]
pub(crate) fn fixture_pool_parent(parent: &Path) -> bool {
    let Some(root) = std::env::var_os("OXIDE_TEST_INTERNAL_ROOT") else {
        return false;
    };
    fixture_parent_is_scoped(parent, Path::new(&root))
}

#[cfg(all(debug_assertions, feature = "test-fixture-pools"))]
fn fixture_parent_is_scoped(parent: &Path, root: &Path) -> bool {
    if !root.is_absolute() {
        return false;
    }
    let Ok(canonical_root) = fs::canonicalize(root) else {
        return false;
    };
    let Ok(checkout) = fs::canonicalize(env!("CARGO_MANIFEST_DIR")) else {
        return false;
    };
    if root != canonical_root
        || !canonical_root.is_dir()
        || canonical_root.parent().is_none()
        || canonical_root.starts_with(checkout)
    {
        return false;
    }
    fs::canonicalize(parent).is_ok_and(|parent| parent.starts_with(canonical_root))
}

pub(super) fn create_pool(path: &Path, budget: u64) -> Result<(), String> {
    let parent = path.parent().ok_or("the pool path has no parent")?;
    let name = path
        .file_name()
        .ok_or("the pool path has no final component")?;
    create_parents(parent)?;
    let parent = fs::canonicalize(parent).map_err(|error| error.to_string())?;
    let available = free_bytes_for_creation(&parent)
        .ok_or("cannot sample host free space for pool creation")?;
    if available < HOST_RESERVE_BYTES {
        let mut message = format!(
            "refusing to create the pool: host free space {} MiB is below the 20 GiB reserve",
            available / (1024 * 1024)
        );
        // Read-only, bounded macOS figures for the same filesystem, after the
        // refusal is decided: they never change the 20 GiB decision.
        if let Some(note) = crate::capacity::diagnose(&parent) {
            message.push('\n');
            message.push_str(&note);
        }
        return Err(message);
    }
    let pool = parent.join(name);
    let backend = Backend::DirectoryBudget;
    eprintln!(
        "oxide: creating the build pool at {} ({} MB soft budget, {}, {})",
        pool.display(),
        budget / 1_000_000,
        backend.tag(),
        backend.bound()
    );
    match init_budget_pool(&pool, budget) {
        Ok(_) => Ok(()),
        // Only the expected race is tolerated: another command created this
        // pool first, which the library reports as its one fixed refusal. Any
        // other error (a permissions failure, a payload in the way, a full
        // disk) is the caller's to see, not a silent success merely because a
        // `config.json` exists (oxide#337).
        Err(LeaseError::InvalidInput("pool already initialized"))
            if pool.join("config.json").is_file() =>
        {
            Ok(())
        }
        Err(error) => Err(lease_error("could not create the pool", &error)),
    }
}

/// Create missing ancestors owner-only; existing ones are left as they are.
pub(super) fn create_parents(path: &Path) -> Result<(), String> {
    if fs::symlink_metadata(path).is_ok() {
        return Ok(());
    }
    let parent = path
        .parent()
        .ok_or("the pool path has no existing ancestor")?;
    create_parents(parent)?;
    // The mode is set at creation, never after it: a `create_dir` followed by
    // `set_permissions` leaves the umask-controlled mode readable to others
    // until the second call (oxide#337).
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(format!("cannot create {}: {error}", path.display())),
    }
}

pub(crate) fn ensure_private_dir(path: &Path) -> Result<(), String> {
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(format!("cannot create {}: {error}", path.display())),
    }
    verify_private_dir(path)
}

/// Open an existing owner-only control directory without following its final
/// path component. The descriptor is suitable for relative control-file I/O.
#[allow(unsafe_code, reason = "Calls libc getuid")]
pub(crate) fn open_control_directory(path: &Path) -> Result<Option<File>, String> {
    let named = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("cannot inspect {}: {error}", path.display())),
    };
    // SAFETY: getuid has no preconditions.
    let uid = unsafe { libc::getuid() };
    if !named.is_dir() || named.uid() != uid || named.mode() & 0o077 != 0 {
        return Err(format!(
            "{} must be an owner-only directory",
            path.display()
        ));
    }
    let directory = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .map_err(|error| format!("cannot open {}: {error}", path.display()))?;
    let opened = directory
        .metadata()
        .map_err(|error| format!("cannot inspect {}: {error}", path.display()))?;
    if !opened.is_dir()
        || opened.uid() != uid
        || opened.mode() & 0o077 != 0
        || opened.dev() != named.dev()
        || opened.ino() != named.ino()
    {
        return Err(format!(
            "{} changed while it was being opened",
            path.display()
        ));
    }
    Ok(Some(directory))
}

pub(super) fn verify_private_dir(path: &Path) -> Result<(), String> {
    if open_control_directory(path)?.is_none() {
        return Err(format!("{} does not exist", path.display()));
    }
    Ok(())
}

/// The pool's admission lock file, created once and opened, but not locked.
#[allow(unsafe_code, reason = "Uses libc getuid, openat")]
pub(super) fn open_admission_file(control: &Path) -> Result<Option<File>, String> {
    let Some(directory) = open_control_directory(control)? else {
        return Ok(None);
    };
    let name = CString::new("admission.lock").map_err(|error| error.to_string())?;
    // Create exclusively, then open the existing lock without `O_CREAT`.
    // Repeating `O_CREAT | O_NOFOLLOW` for every contender races with the
    // creator on this platform and can report a spurious `ENOENT`, refusing
    // a valid admission. Both steps keep `O_NOFOLLOW`, so a symlink is never
    // followed, and creation is exclusive so no second file is ever written.
    let mut fd = -1;
    let mut last = None;
    for _ in 0..3 {
        // SAFETY: `name` is a live CString with initialized bytes through its
        // terminator, and `directory` owns a live descriptor until `openat`
        // ends.
        fd = unsafe {
            libc::openat(
                directory.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDWR | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600,
            )
        };
        if fd >= 0 {
            break;
        }
        let create_error = std::io::Error::last_os_error();
        if create_error.kind() != std::io::ErrorKind::AlreadyExists {
            return Err(format!(
                "cannot create admission lock in {}: {create_error}",
                control.display()
            ));
        }
        // SAFETY: as above; the existing lock must still be a regular file.
        fd = unsafe {
            libc::openat(
                directory.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDWR | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd >= 0 {
            break;
        }
        let error = std::io::Error::last_os_error();
        let retry = error.kind() == std::io::ErrorKind::NotFound;
        last = Some(error);
        if !retry {
            break;
        }
    }
    if fd < 0 {
        // A missing lock is absence, and only absence: a symlinked, unreadable
        // or otherwise unusable lock is an error the caller must treat as
        // unknown custody, never as "no lock".
        let error = last.unwrap_or_else(|| std::io::Error::from_raw_os_error(libc::ENOENT));
        if error.kind() == std::io::ErrorKind::NotFound {
            return Ok(None);
        }
        return Err(format!(
            "cannot open admission lock in {}: {error}",
            control.display()
        ));
    }
    // SAFETY: `fd` is a newly opened descriptor owned by this function.
    let file = unsafe { File::from_raw_fd(fd) };
    let metadata = file.metadata().map_err(|error| error.to_string())?;
    // SAFETY: getuid has no preconditions.
    let uid = unsafe { libc::getuid() };
    if !metadata.is_file() || metadata.uid() != uid || metadata.mode() & 0o077 != 0 {
        return Err(format!(
            "{} must be an owner-only file",
            control.join("admission.lock").display()
        ));
    }
    Ok(Some(file))
}

/// Take the internal pool's existing admission lock for metadata updates and
/// command admission. Only lock files may be created; the control
/// directory must already exist.
pub(crate) fn lock_admission(control: &Path) -> Result<AdmissionLock, String> {
    lock_named_admission(control, "admission")
}

pub(super) fn lock_named_admission(control: &Path, what: &str) -> Result<AdmissionLock, String> {
    let file = required_admission_file(control)?;
    let priority = private_file(&control.join(RELEASE_PRIORITY), true)?;
    let started = Instant::now();
    crate::budget::lock_with(what, || try_admission_turn(&file, priority.as_ref()))?;
    Ok(AdmissionLock::acquired_for(file, started, control))
}

/// Try one turn. Keep the priority probe across the nonblocking admission
/// flock so a contender cannot race between the two after release announces.
fn try_admission_turn(file: &File, priority: Option<&File>) -> Result<bool, String> {
    let Some(priority) = priority else {
        return flock_nonblocking(file);
    };
    if !flock_nonblocking(priority)? {
        return Ok(false);
    }
    let acquired = flock_nonblocking(file);
    flock(priority, libc::LOCK_UN)?;
    acquired
}

/// The placement and broker callbacks get one turn, then return to their
/// cancellable wait loops.
pub(super) fn try_admission(control: &Path, file: File) -> Result<Option<AdmissionLock>, String> {
    let priority = private_file(&control.join(RELEASE_PRIORITY), true)?
        .ok_or("could not open the release priority lock")?;
    let started = Instant::now();
    let _timing = oxide_storage::timing::span(oxide_storage::timing::Phase::AdmissionLock);
    Ok(try_admission_turn(&file, Some(&priority))?
        .then(|| AdmissionLock::acquired_for(file, started, control)))
}

pub(super) fn prepare_front_door_pool(pool: &Path, context: &str) -> Result<LedgerView, String> {
    let result = prepare_pool(pool);
    if result != Err(LeaseError::WriterFenceBusy) {
        return result.map_err(|error| lease_error(context, &error));
    }
    // The pool-first open has dropped the pool lock. Wait for admission in
    // the normal order, under the command's budget, and reread the state
    // before publishing. Subsequent pool opens see the durable generation.
    let control = pool.join(MANAGED_NAME);
    {
        let _admission = lock_admission(&control)?;
        publish_writer_generation(&control)?;
    }
    prepare_pool(pool).map_err(|error| lease_error(context, &error))
}

pub(crate) fn publish_writer_generation(control: &Path) -> Result<(), String> {
    fence_admission_writer(control)
        .map_err(|error| lease_error("cannot fence the Oxide writer", &error))
}

pub(super) fn check_writer_generation(control: &Path) -> Result<(), String> {
    check_control_writer(control)
        .map_err(|error| lease_error("cannot open the Oxide writer", &error))
}

fn required_admission_file(control: &Path) -> Result<File, String> {
    // An absent control directory names itself; every other failure to reach
    // an open descriptor is the precise error [`open_admission_file`] reports,
    // so "no lock" and "cannot tell" are never confused.
    open_admission_file(control)?.ok_or_else(|| format!("{} does not exist", control.display()))
}

// Shared among releasers. Ordinary contenders take it exclusively only for
// one nonblocking flock, never across a sleep or an admission critical section.
// The kernel withdraws the announcement if a releaser dies.
pub(super) const RELEASE_PRIORITY: &str = "admission-release.lock";

pub(super) fn lock_release_admission(
    control: &Path,
    pool: &Path,
    bound: Option<Duration>,
) -> Result<AdmissionLock, String> {
    let file = required_admission_file(control)?;
    let priority = private_file(&control.join(RELEASE_PRIORITY), true)?
        .ok_or("could not open the release priority lock")?;
    let started = Instant::now();
    let _timing = oxide_storage::timing::span(oxide_storage::timing::Phase::AdmissionLock);
    let check_priority = if bound.is_none() {
        flock(&priority, libc::LOCK_SH)?;
        None
    } else {
        Some(&priority)
    };
    wait_release_admission(&file, Duration::from_secs(5), bound, check_priority, || {
        let slot = snapshot(pool)
            .ok()
            .and_then(|view| view.evicting_slot_ids.into_iter().next());
        eprintln!("{}", admission_wait_message(slot.as_deref()));
    })?;
    Ok(AdmissionLock::acquired_for(file, started, control))
}

/// A lost slot is recovered to idle and then evicted; the message says so and
/// names the record it was in, instead of calling a held slot deleted.
pub(super) fn idle_slot_evicted_message(slot_id: &str, record: &str) -> String {
    format!("oxide: evicted idle slot {slot_id}; the slot was {record}")
}

pub(super) fn admission_wait_message(slot: Option<&str>) -> String {
    match slot {
        Some(id) => format!("oxide: waiting for the admission lock (slot {id} is recorded as being deleted; its current writer is unknown)"),
        None => "oxide: waiting for the admission lock (holder unknown)".to_owned(),
    }
}

/// Debug builds only, for the release-wait regression. With
/// `OXIDE_TEST_RELEASE_GATE=<dir>`, the first release wait in the process
/// writes `release.entered` and waits for `release.held`. After its first
/// failed lock attempt it writes `release.contended` and waits for
/// `release.expire`, then ends the admission window. The next failed attempt
/// writes `release.post-expiry`. The test drives every step through files, so
/// no clock decides the order.
#[cfg(debug_assertions)]
mod release_gate {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU8, Ordering};
    use std::time::{Duration, Instant};

    /// Safety bound for a test that never writes its next gate. It is not a
    /// timing assumption: the test writes every gate it waits on.
    const BOUND: Duration = Duration::from_secs(120);

    /// 1: entered, waiting for `held`; 2: contended, waiting for `expire`;
    /// 3: budget ended, waiting for the next failed attempt; 4: done.
    static PHASE: AtomicU8 = AtomicU8::new(0);

    fn gate_dir() -> Option<PathBuf> {
        std::env::var_os("OXIDE_TEST_RELEASE_GATE").map(PathBuf::from)
    }

    fn touch(dir: &Path, name: &str) {
        let _ = std::fs::write(dir.join(name), "");
    }

    fn wait_for(path: &Path) {
        let until = Instant::now() + BOUND;
        while !path.exists() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Before the first lock attempt: announce the wait, and hold until the
    /// test holds the admission lock.
    pub(super) fn enter() {
        let Some(dir) = gate_dir() else { return };
        if PHASE
            .compare_exchange(0, 1, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        touch(&dir, "release.entered");
        wait_for(&dir.join("release.held"));
    }

    /// After each failed lock attempt. The first failure shows the test that
    /// the wait is active against the held lock, and waits until the test ends
    /// the budget. The next failure after that proves the wait saw the ended
    /// budget while the lock was still held.
    pub(super) fn after_failed_attempt() {
        let Some(dir) = gate_dir() else { return };
        match PHASE.load(Ordering::SeqCst) {
            1 => {
                PHASE.store(2, Ordering::SeqCst);
                touch(&dir, "release.contended");
                wait_for(&dir.join("release.expire"));
                crate::budget::expire_admission_for_test();
                PHASE.store(3, Ordering::SeqCst);
            }
            3 => {
                PHASE.store(4, Ordering::SeqCst);
                touch(&dir, "release.post-expiry");
            }
            _ => {}
        }
    }
}

/// Wait for admission to return custody. Ticket cleanup keeps its own bound.
/// Slot release waits even after the progress notice because Cargo may have
/// completed and there is still a durable lease to hand back.
pub(super) fn wait_release_admission(
    file: &File,
    notice_delay: Duration,
    bound: Option<Duration>,
    check_priority: Option<&File>,
    notice: impl FnOnce(),
) -> Result<(), String> {
    #[cfg(debug_assertions)]
    release_gate::enter();
    let started = Instant::now();
    let mut notice = Some(notice);
    loop {
        if try_admission_turn(file, check_priority)? {
            return Ok(());
        }
        #[cfg(debug_assertions)]
        release_gate::after_failed_attempt();
        let waited = started.elapsed();
        if let Some(bound) = bound.filter(|bound| waited >= *bound) {
            return Err(format!(
                "gave up waiting for the admission lock after {:.1}s (the {:.0}s bound was reached; the notice above names its holder)",
                waited.as_secs_f64(),
                bound.as_secs_f64()
            ));
        }
        if notice.is_some() && waited >= notice_delay {
            if let Some(notice) = notice.take() {
                notice();
            }
            if bound.is_none() {
                return flock(file, libc::LOCK_EX);
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Test-only: record one active record for `checkout` in `store` and take its
/// lock the way a live command holds it. The returned file keeps it held.
#[cfg(test)]
pub fn hold_record_for_tests(store: &Store, checkout: &Path, id: u64) -> File {
    let mut state = store.load().unwrap();
    let mut entry = Record {
        id,
        identity: "identity".to_owned(),
        compatibility: "key".to_owned(),
        profile: "quick".to_owned(),
        checkout: Some(checkout.to_path_buf()),
        phase: Phase::Running,
        process_group: None,
        last_used: 1,
        holder: Some(Holder {
            pid: 41,
            started_ms: 7,
            lease_holder: "oxide-41-3".to_owned(),
            command: None,
        }),
        lease_id: Some("v1.a.1.1.1".to_owned()),
        pending_recovery: None,
        retired: None,
        lost: None,
        last_used_ms: None,
    };
    entry.phase = Phase::Running;
    state.records.push(entry);
    store.save(&state).unwrap();
    let Probe::Free(file) = probe_lock(&store.lock_path(id), true).unwrap() else {
        panic!("a fresh record lock is free");
    };
    file
}

/// Open an owner-only regular control file without following symlinks.
pub(crate) fn private_file(path: &Path, create: bool) -> Result<Option<File>, String> {
    open_private_file(path, true, create)
}

pub(super) fn read_private_file(path: &Path) -> Result<Option<File>, String> {
    open_private_file(path, false, false)
}

#[allow(unsafe_code, reason = "Calls libc getuid")]
fn open_private_file(path: &Path, writable: bool, create: bool) -> Result<Option<File>, String> {
    let mut options = OpenOptions::new();
    options
        .read(true)
        .write(writable)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    if create {
        options.create(true).mode(0o600);
    }
    let file = match options.open(path) {
        Ok(file) => file,
        Err(error) if !create && error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("cannot open {}: {error}", path.display())),
    };
    let metadata = file.metadata().map_err(|error| error.to_string())?;
    // SAFETY: getuid has no preconditions.
    let uid = unsafe { libc::getuid() };
    if !metadata.is_file() || metadata.uid() != uid || metadata.mode() & 0o077 != 0 {
        return Err(format!("{} must be an owner-only file", path.display()));
    }
    Ok(Some(file))
}

/// The bytes of one private control file, read at most `max` bytes. `Ok(None)`
/// means the file is absent. A file longer than `max` is an error, never a
/// truncated read, so a caller cannot parse a prefix of an oversized document.
pub(super) fn bounded_read(path: &Path, max: u64) -> Result<Option<Vec<u8>>, String> {
    let Some(file) = read_private_file(path)? else {
        return Ok(None);
    };
    read_bounded_file(&file, path, max).map(Some)
}

fn read_bounded_file(file: &File, path: &Path, max: u64) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    file.take(max + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    if bytes.len() as u64 > max {
        return Err(format!("{} exceeds its byte limit", path.display()));
    }
    Ok(bytes)
}

/// One control state document through the shared parser (`parse_state`), the
/// same acceptance test the writer and the owned-outputs fence use. `Ok(None)`
/// is an absent document; every other failure is an error.
pub(super) fn read_state(path: &Path) -> Result<Option<State>, String> {
    bounded_read(path, MAX_STATE_BYTES)?
        .map(|bytes| parse_state(&bytes))
        .transpose()
}

/// An open descriptor pins the observed inode across atomic replacements.
/// Its change time also catches a non-cooperative in-place replacement.
pub(super) struct FileStamp {
    _file: File,
    fingerprint: (u64, u64, i64, i64, u64),
}

impl FileStamp {
    fn fingerprint(file: &File) -> Result<(u64, u64, i64, i64, u64), String> {
        let metadata = file.metadata().map_err(|error| error.to_string())?;
        Ok((
            metadata.dev(),
            metadata.ino(),
            metadata.ctime(),
            metadata.ctime_nsec(),
            metadata.len(),
        ))
    }

    pub(super) fn still_current(&self, path: &Path) -> Result<bool, String> {
        let Some(file) = private_file(path, false)? else {
            return Ok(false);
        };
        Ok(self.fingerprint == Self::fingerprint(&file)?)
    }
}

pub(super) fn read_stamped_file(
    path: &Path,
    max_bytes: u64,
) -> Result<Option<(Vec<u8>, FileStamp)>, String> {
    let Some(file) = private_file(path, false)? else {
        return Ok(None);
    };
    let fingerprint = FileStamp::fingerprint(&file)?;
    let bytes = read_bounded_file(&file, path, max_bytes)?;
    Ok(Some((
        bytes,
        FileStamp {
            _file: file,
            fingerprint,
        },
    )))
}

pub(super) fn read_stamped_state(
    path: &Path,
    parse: impl FnOnce(&[u8]) -> Result<State, String>,
) -> Result<(State, Option<FileStamp>), String> {
    let Some((bytes, stamp)) = read_stamped_file(path, MAX_STATE_BYTES)? else {
        return Ok((State::default(), None));
    };
    let state = parse(&bytes)?;
    oxide_storage::lease::admission_cost::front::count(|sample| {
        sample.control_records += state.records.len();
    });
    Ok((state, Some(stamp)))
}

pub(super) fn file_still_current(stamp: Option<&FileStamp>, path: &Path) -> Result<bool, String> {
    match stamp {
        Some(stamp) => stamp.still_current(path),
        None => private_file(path, false).map(|file| file.is_none()),
    }
}

/// The state document of one control directory. `Ok(None)` means no state
/// exists: the directory or its `state.json` is absent. Every other failure to
/// inspect or read it is an error, never "no records". `exists()` maps every
/// metadata error to `false`, so it is not used for this. A symlink or other
/// non-directory at the control path is refused.
pub(super) fn read_control_state_if_present(control: &Path) -> Result<Option<State>, String> {
    if !control_directory_present(control)? {
        return Ok(None);
    }
    read_state(&control.join("state.json"))
}

pub(super) fn read_stamped_control(control: &Path) -> Result<(State, Option<FileStamp>), String> {
    if !control_directory_present(control)? {
        return Ok((State::default(), None));
    }
    read_stamped_state(&control.join("state.json"), parse_state)
}

pub(super) fn control_still_current(
    control: &Path,
    stamp: Option<&FileStamp>,
) -> Result<bool, String> {
    if !control_directory_present(control)? {
        return Ok(stamp.is_none());
    }
    file_still_current(stamp, &control.join("state.json"))
}

fn control_directory_present(control: &Path) -> Result<bool, String> {
    match fs::symlink_metadata(control) {
        Ok(metadata) if metadata.is_dir() => Ok(true),
        Ok(_) => Err(format!("{} is not a real directory", control.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!(
            "{} cannot be inspected: {error}",
            control.display()
        )),
    }
}

/// Replace `dir/name` with `bytes`, atomically and durably. The bytes go to a
/// fresh owner-only temp file in `dir`, created exclusively, synced, renamed
/// over `name`, and then `dir` is synced so the rename itself survives a crash.
/// Any failure removes the temp file. The temp name carries this process's ID
/// and a counter, so a temp left by a crashed writer never blocks a later one.
pub(crate) fn atomic_write_private(dir: &Path, name: &str, bytes: &[u8]) -> std::io::Result<()> {
    stage_private_write(dir, name, bytes)?.publish()?.sync()
}

/// The data is durable in a private temporary file. Publishing it requires
/// only the rename under the lock, then a directory sync once the lock is
/// free. A stale preparation unlinks its temp.
pub(super) struct StagedWrite {
    temp: Option<PathBuf>,
    dest: PathBuf,
    dir: File,
}

/// A published rename that is not durable yet. Sync it after releasing the
/// admission and pool locks, and before relying on the write surviving a
/// crash: on macOS the sync flushes the whole device and can take minutes
/// (oxide#538).
#[must_use = "a rename is durable only once its directory is synced"]
pub(super) struct Published {
    dir: File,
    path: PathBuf,
}

impl Published {
    pub(super) fn sync(self) -> std::io::Result<()> {
        let _flush = oxide_storage::lease::admission_cost::front::span(
            oxide_storage::lease::admission_cost::front::Phase::Flush,
        );
        disk_sync::directory(&self.dir, disk_sync::directory_name(&self.path))
    }

    /// The directory, for a later writer that syncs it before its own rename.
    pub(super) fn into_directory(self) -> PathBuf {
        self.path
    }
}

impl StagedWrite {
    pub(super) fn publish(mut self) -> std::io::Result<Published> {
        let temp = self
            .temp
            .as_ref()
            .expect("staged write has a temporary file");
        disk_sync::rename(temp, &self.dest, disk_sync::file_name(&self.dest))?;
        self.temp = None;
        Ok(Published {
            dir: self.dir.try_clone()?,
            path: self
                .dest
                .parent()
                .map_or_else(PathBuf::new, Path::to_path_buf),
        })
    }
}

impl Drop for StagedWrite {
    fn drop(&mut self) {
        if let Some(temp) = &self.temp {
            let _ = fs::remove_file(temp);
        }
    }
}

pub(super) fn stage_private_write(
    dir: &Path,
    name: &str,
    bytes: &[u8],
) -> std::io::Result<StagedWrite> {
    stage_private_write_with_sequence(dir, name, bytes, &STAGE_SEQUENCE)
}

static STAGE_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// Bound stale-name retries so a damaged directory cannot make staging loop forever.
const STAGE_ATTEMPTS: usize = 32;

fn stage_private_write_with_sequence(
    dir: &Path,
    name: &str,
    bytes: &[u8],
    sequence: &AtomicU64,
) -> std::io::Result<StagedWrite> {
    let directory = File::open(dir)?;
    let (temp, mut file) = create_stage_file(dir, name, sequence)?;
    let staged = StagedWrite {
        temp: Some(temp),
        dest: dir.join(name),
        dir: directory,
    };
    file.write_all(bytes)?;
    let _flush = oxide_storage::lease::admission_cost::front::span(
        oxide_storage::lease::admission_cost::front::Phase::Flush,
    );
    disk_sync::file(&file, disk_sync::file_name(&staged.dest))?;
    Ok(staged)
}

fn create_stage_file(
    dir: &Path,
    name: &str,
    sequence: &AtomicU64,
) -> std::io::Result<(PathBuf, File)> {
    for _ in 0..STAGE_ATTEMPTS {
        let temp = dir.join(format!(
            "{name}.{}.{}.tmp",
            std::process::id(),
            sequence.fetch_add(1, Ordering::Relaxed)
        ));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&temp)
        {
            Ok(file) => return Ok((temp, file)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        format!("cannot find an unused staging name for {name}"),
    ))
}

pub(super) enum Probe {
    Free(File),
    Held,
    Missing,
}

/// Try an exclusive lock without blocking.
pub(super) fn probe_lock(path: &Path, create: bool) -> Result<Probe, String> {
    probe_lock_with(path, create, libc::LOCK_EX)
}

/// Observe a lock held exclusively by its owner. Concurrent observations
/// share the lock so they cannot be mistaken for a live owner.
pub(super) fn observe_lock(path: &Path) -> Result<Probe, String> {
    probe_lock_with(path, false, libc::LOCK_SH)
}

fn probe_lock_with(path: &Path, create: bool, operation: libc::c_int) -> Result<Probe, String> {
    oxide_storage::lease::admission_cost::front::count(|sample| sample.control_probes += 1);
    let file = if operation == libc::LOCK_SH {
        read_private_file(path)?
    } else {
        private_file(path, create)?
    };
    let Some(file) = file else {
        return Ok(Probe::Missing);
    };
    if flock_try(&file, operation)
        .map_err(|error| format!("cannot lock {}: {error}", path.display()))?
    {
        Ok(Probe::Free(file))
    } else {
        Ok(Probe::Held)
    }
}

/// A blocking exclusive `flock` for test fixtures.
#[cfg(test)]
pub(crate) fn flock_blocking(file: &File) -> Result<(), String> {
    flock(file, libc::LOCK_EX)
}

/// One nonblocking exclusive `flock` attempt; `true` when the lock was taken.
pub(crate) fn flock_nonblocking(file: &File) -> Result<bool, String> {
    flock_try(file, libc::LOCK_EX)
}

pub(crate) fn flock_shared_nonblocking(file: &File) -> Result<bool, String> {
    flock_try(file, libc::LOCK_SH)
}

#[allow(unsafe_code, reason = "Calls libc flock")]
fn flock_try(file: &File, operation: libc::c_int) -> Result<bool, String> {
    // SAFETY: the descriptor is open for the duration of the call.
    if unsafe { libc::flock(file.as_raw_fd(), operation | libc::LOCK_NB) } == 0 {
        return Ok(true);
    }
    let error = std::io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::EWOULDBLOCK) {
        Ok(false)
    } else {
        Err(format!("cannot lock the control file: {error}"))
    }
}

#[allow(unsafe_code, reason = "Calls libc flock")]
fn flock(file: &File, operation: libc::c_int) -> Result<(), String> {
    loop {
        // SAFETY: the descriptor is open for the duration of the call.
        if unsafe { libc::flock(file.as_raw_fd(), operation) } == 0 {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            return Err(format!("cannot take the Oxide admission lock: {error}"));
        }
    }
}

#[allow(unsafe_code, reason = "Calls libc statfs")]
pub(crate) fn statfs(path: &Path) -> Option<libc::statfs> {
    let mut bytes = path.as_os_str().as_bytes().to_vec();
    bytes.push(0);
    let mut sample = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: `bytes` is NUL-terminated and `sample` is valid for writes.
    let result = unsafe { libc::statfs(bytes.as_ptr().cast(), sample.as_mut_ptr()) };
    // SAFETY: statfs initialised `sample` when it returned 0.
    (result == 0).then(|| unsafe { sample.assume_init() })
}

pub(super) fn lease_error(context: &str, error: &LeaseError) -> String {
    if *error == LeaseError::WriterUpdated {
        WRITER_UPDATED.set(true);
    }
    format!("{context}: {} ({error})", error.reason())
}

thread_local! {
    // Store callers use String errors and some add context or prefer a budget
    // result. Preserve the typed lock refusal through those front-door paths.
    pub(super) static WRITER_UPDATED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether this command saw a writer-update refusal, consumed by the read.
///
/// `main` asks exactly once, after the command ran, so a refusal is still
/// reported with its own exit code. Taking the flag keeps it from poisoning
/// every later command on this thread, which a plain read did after one
/// `WriterUpdated` (oxide#337).
pub(crate) fn writer_updated() -> bool {
    WRITER_UPDATED.take()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::path::PathBuf;

    #[cfg(all(debug_assertions, feature = "test-fixture-pools"))]
    #[test]
    fn fixture_pool_scope_rejects_escape_and_invalid_roots() {
        use std::os::unix::fs::symlink;

        let fixture = fixture("reserve-scope");
        let root = fixture.path().join("root");
        let nested = root.join("nested");
        fs::create_dir_all(&nested).unwrap();
        symlink(fixture.path(), root.join("escape")).unwrap();
        symlink(&root, fixture.path().join("alias")).unwrap();
        assert!(fixture_parent_is_scoped(&root, &root));
        assert!(fixture_parent_is_scoped(&nested, &root));
        assert!(!fixture_parent_is_scoped(fixture.path(), &root));
        assert!(!fixture_parent_is_scoped(&root.join("escape"), &root));
        assert!(!fixture_parent_is_scoped(
            &root,
            &fixture.path().join("alias")
        ));
        assert!(!fixture_parent_is_scoped(&root, Path::new("/")));
        assert!(!fixture_parent_is_scoped(&root, Path::new("relative")));
        assert!(!fixture_parent_is_scoped(
            &root,
            Path::new(env!("CARGO_MANIFEST_DIR"))
        ));
    }

    struct Fixture(PathBuf);

    impl Fixture {
        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn fixture(label: &str) -> Fixture {
        let base = crate::test_fixture::temp_dir();
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos());
        let root = base.join(format!(
            "oxide-control-io-{label}-{}-{nonce}",
            std::process::id()
        ));
        fs::create_dir_all(&root).expect("fixture");
        Fixture(root)
    }

    struct UmaskGuard(libc::mode_t);

    impl UmaskGuard {
        #[allow(unsafe_code, reason = "Calls libc umask")]
        fn set(mask: libc::mode_t) -> Self {
            // SAFETY: the adoption suite serializes tests while umask is changed.
            Self(unsafe { libc::umask(mask) })
        }
    }

    #[allow(unsafe_code, reason = "Calls libc umask")]
    impl Drop for UmaskGuard {
        fn drop(&mut self) {
            // SAFETY: this restores the process umask captured when the guard was created.
            unsafe { libc::umask(self.0) };
        }
    }

    /// Regression: `create_dir` followed by `set_permissions` left a window in
    /// which a new directory carried the umask-controlled mode. The mode is set
    /// at creation now, so even a fully permissive umask cannot widen it.
    #[test]
    fn new_private_directories_are_owner_only_from_creation() {
        let root = fixture("private-mode");
        let umask = UmaskGuard::set(0);
        let nested = create_parents(&root.path().join("a/b/c"));
        let private = ensure_private_dir(&root.path().join("private"));
        drop(umask);
        nested.expect("the ancestors");
        private.expect("the private directory");
        for path in [
            root.path().join("a"),
            root.path().join("a/b"),
            root.path().join("a/b/c"),
            root.path().join("private"),
        ] {
            let mode = fs::symlink_metadata(&path).expect("directory").mode() & 0o777;
            assert_eq!(mode, 0o700, "{} has mode {mode:o}", path.display());
        }
    }

    #[test]
    fn an_existing_directory_is_left_as_it_is() {
        let root = fixture("existing");
        let existing = root.path().join("existing");
        fs::create_dir(&existing).expect("fixture directory");
        fs::set_permissions(&existing, fs::Permissions::from_mode(0o755)).expect("mode");
        create_parents(&existing).expect("existing ancestors are accepted");
        ensure_private_dir(&existing).expect_err("a readable directory is not private");
        assert_eq!(
            fs::symlink_metadata(&existing).expect("directory").mode() & 0o777,
            0o755
        );
    }

    #[test]
    fn bounded_read_accepts_an_owner_read_only_file() {
        let root = fixture("read-only");
        let path = root.path().join("state");
        fs::write(&path, b"state").expect("write fixture");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o400)).expect("read-only mode");

        assert_eq!(
            bounded_read(&path, 16).expect("read owner-only file"),
            Some(b"state".to_vec())
        );
    }

    #[test]
    fn staged_write_skips_a_stale_next_temp_name() {
        let root = fixture("stale-stage");
        let sequence = AtomicU64::new(0);
        let stale = root
            .path()
            .join(format!("state.{}.0.tmp", std::process::id()));
        fs::write(&stale, b"stale").expect("stale staging file");

        let staged = stage_private_write_with_sequence(root.path(), "state", b"fresh", &sequence)
            .expect("retry after stale staging file");
        let temp = staged.temp.as_ref().expect("temporary staging file");
        assert!(temp.ends_with(format!("state.{}.1.tmp", std::process::id())));
        assert_eq!(fs::read(&stale).expect("read stale file"), b"stale");
        staged
            .publish()
            .and_then(Published::sync)
            .expect("publish staged file");
        assert_eq!(
            fs::read(root.path().join("state")).expect("published file"),
            b"fresh"
        );
    }
}
