//! The pool's exclusive lock: bounded waits, probes and the trash-sweep test hooks.

use super::{
    admission_cost, current_uid, fs, io_error, AsRawFd, Duration, File, Instant, LeaseError,
    MetadataExt, OpenOptions, OpenOptionsExt, Path, PermissionsExt, LOCK_NAME,
};
use serde::{Deserialize, Serialize};
use std::os::unix::fs::FileExt;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum LockPhase {
    Initialize,
    PoolOpen,
    Accounting,
    Adoption,
    Reserve,
    Eviction,
    TrashSettlement,
    Release,
}

impl From<admission_cost::Phase> for LockPhase {
    fn from(phase: admission_cost::Phase) -> Self {
        match phase {
            admission_cost::Phase::Accounting => Self::Accounting,
            admission_cost::Phase::Adoption => Self::Adoption,
            admission_cost::Phase::Reserve => Self::Reserve,
            admission_cost::Phase::Eviction => Self::Eviction,
        }
    }
}

// The existing lock inode carries the advisory record. Older binaries ignore
// its contents and still lock the same inode. Neither a missing record nor a
// failed diagnostic read or write affects the flock or lease state.
#[derive(Deserialize, Serialize)]
struct Holder {
    pid: libc::pid_t,
    phase: LockPhase,
    acquired_ms: u64,
    pin: Option<String>,
}

const HOLDER_BYTES: usize = 512;

fn binary_pin(pin: &str) -> bool {
    pin.len() == 40 && pin.bytes().all(|byte| byte.is_ascii_hexdigit())
}

impl Holder {
    fn record(file: &File, phase: LockPhase) {
        let Ok(pid) = libc::pid_t::try_from(std::process::id()) else {
            return;
        };
        let acquired_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |age| u64::try_from(age.as_millis()).unwrap_or(u64::MAX));
        let pin = option_env!("OXIDE_BUILD_PIN")
            .or(option_env!("OXIDE_RELEASE_PIN"))
            .filter(|pin| binary_pin(pin))
            .map(str::to_owned);
        if let Ok(bytes) = serde_json::to_vec(&Self {
            pid,
            phase,
            acquired_ms,
            pin,
        }) {
            // Clear before writing so a partial write cannot be completed by
            // bytes from the previous holder. No durable write is needed.
            let _ = file.set_len(0).and_then(|()| file.write_all_at(&bytes, 0));
        }
    }

    fn read(file: &File) -> Option<Self> {
        let mut bytes = [0; HOLDER_BYTES];
        let count = file.read_at(&mut bytes, 0).ok()?;
        (count < bytes.len())
            .then(|| serde_json::from_slice::<Self>(&bytes[..count]).ok())
            .flatten()
            .filter(|holder| holder.pid > 0)
    }

    fn describe(&self) -> String {
        let mut description = format!(
            "recorded holder: oxide pid {}, phase {:?}, acquired at Unix time {}.{:03}",
            self.pid,
            self.phase,
            self.acquired_ms / 1000,
            self.acquired_ms % 1000
        );
        if let Some(pin) = self.pin.as_deref().filter(|pin| binary_pin(pin)) {
            use std::fmt::Write as _;
            let _ = write!(description, ", pin {pin}");
        }
        if pid_is_gone(self.pid) {
            description.push_str(" (stale record: PID is gone; current holder unknown)");
        }
        description
    }
}

#[allow(unsafe_code, reason = "Calls libc kill to describe a diagnostic PID")]
fn pid_is_gone(pid: libc::pid_t) -> bool {
    // SAFETY: positive PID and signal zero only query existence.
    // A live PID may have been reused.
    pid > 0
        && unsafe { libc::kill(pid, 0) } != 0
        && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

#[derive(Debug)]
pub(crate) struct LockedPoolFile {
    file: File,
    diagnostic: bool,
}

impl Drop for LockedPoolFile {
    fn drop(&mut self) {
        if self.diagnostic {
            // Clear while this descriptor still holds the flock.
            let _ = self.file.set_len(0);
        }
    }
}

pub(super) fn lock_pool(pool: &Path, phase: LockPhase) -> Result<LockedPoolFile, LeaseError> {
    lock_pool_inner(pool, phase, true, false)
}

/// Whether a descriptor in this process holds the pool lock. A test seam: a
/// fresh non-blocking exclusive `flock` fails while a holder exists, so a test
/// can assert that a pass ran with the lock released.
#[cfg(test)]
#[allow(unsafe_code, reason = "Calls libc flock")]
pub(crate) fn pool_lock_is_held(pool: &Path) -> bool {
    let Ok(file) = OpenOptions::new()
        .read(true)
        .write(true)
        .open(pool.join(LOCK_NAME))
    else {
        return false;
    };
    // SAFETY: the descriptor stays open for both calls and owns no lock after
    // the explicit unlock.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return true;
    }
    unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
    false
}

/// Whether the last settle pass on this thread ran every Barge eviction with the
/// pool lock released.
#[cfg(test)]
pub(crate) fn last_settle_held_no_pool_lock() -> bool {
    super::pending::last_settle_held_no_pool_lock()
}

#[cfg(test)]
pub(crate) fn fail_next_trash_sweep() {
    super::pending::fail_next_sweep();
}

pub(super) fn lock_pool_inner(
    pool: &Path,
    phase: LockPhase,
    create: bool,
    notice: bool,
) -> Result<LockedPoolFile, LeaseError> {
    let (deadline, bound) = pool_lock_deadline(Instant::now());
    lock_pool_until(pool, phase, create, notice, deadline, bound)
}

pub(super) fn lock_pool_until(
    pool: &Path,
    phase: LockPhase,
    create: bool,
    notice: bool,
    deadline: Instant,
    bound: &'static str,
) -> Result<LockedPoolFile, LeaseError> {
    let _phase = admission_cost::front::span(admission_cost::front::Phase::PoolWait);
    let (file, diagnostic) = open_pool_lock_file(pool, create)?;
    wait_for_pool_lock(
        &file,
        notice.then_some(POOL_LOCK_NOTICE),
        deadline,
        bound,
        || {
            diagnostic
                .then(|| Holder::read(&file))
                .flatten()
                .map_or_else(|| "holder unknown".to_owned(), |holder| holder.describe())
        },
    )?;
    if diagnostic {
        Holder::record(&file, phase);
    }
    Ok(LockedPoolFile { file, diagnostic })
}

/// Open the pool lock without creating it when `create` is false, validating
/// the same private inode `lock_pool_until` accepts.
fn open_pool_lock_file(pool: &Path, create: bool) -> Result<(File, bool), LeaseError> {
    let path = pool.join(LOCK_NAME);
    let existing = match fs::symlink_metadata(&path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.is_file() {
                return Err(LeaseError::UnsafePath("lock file must be a regular file"));
            }
            Some(metadata)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound && create => None,
        Err(error) => return Err(io_error(error)),
    };
    let mut options = OpenOptions::new();
    options
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK);
    if create {
        options.create(true);
    }
    let file = options.open(&path).map_err(io_error)?;
    let metadata = file.metadata().map_err(io_error)?;
    if !metadata.is_file()
        || metadata.permissions().mode() & 0o077 != 0
        || metadata.uid() != current_uid()
        || existing
            .is_some_and(|before| before.dev() != metadata.dev() || before.ino() != metadata.ino())
    {
        return Err(LeaseError::UnsafePath("lock file must be private"));
    }
    // The flock remains usable on an existing hard-linked inode; only a
    // private, single-link lock file is suitable for diagnostic writes.
    let diagnostic = metadata.nlink() == 1;
    Ok((file, diagnostic))
}

/// Whether another process currently holds the pool lock. A missing lock file
/// is reported as not held; an unsafe lock file still refuses.
#[allow(unsafe_code, reason = "Calls libc flock")]
pub(super) fn pool_lock_held(pool: &Path) -> Result<bool, LeaseError> {
    let path = pool.join(LOCK_NAME);
    match fs::symlink_metadata(&path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(io_error(error)),
        Ok(_) => {}
    }
    let (file, _) = open_pool_lock_file(pool, false)?;
    loop {
        // SAFETY: the descriptor stays open through probe and unlock.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            // SAFETY: this process took the lock above and releases it here.
            let _ = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
            return Ok(false);
        }
        let error = std::io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::EWOULDBLOCK) => return Ok(true),
            Some(libc::EINTR) => {}
            _ => {
                return Err(LeaseError::Io(format!(
                    "exclusive pool lock probe failed: {error}"
                )))
            }
        }
    }
}

/// Wait for an already-present pool lock held by a concurrent initializer,
/// without recording a holder or creating a lock file.
pub(super) fn wait_existing_pool_lock(pool: &Path) -> Result<(), LeaseError> {
    let _phase = admission_cost::front::span(admission_cost::front::Phase::PoolWait);
    let (deadline, bound) = pool_lock_deadline(Instant::now());
    let (file, _) = open_pool_lock_file(pool, false)?;
    wait_for_pool_lock(&file, None, deadline, bound, || "holder unknown".to_owned())
}

/// The longest a pool-lock wait may notice a holder before it gives up, after
/// the one progress line.
const POOL_LOCK_NOTICE: Duration = Duration::from_secs(5);
/// The bound for a pool-lock wait with no admission budget. Holds on the pool
/// lock are short (eviction moves trees out of the lock), so this is only a
/// backstop against a stale or unreachable holder.
pub(super) const POOL_LOCK_BOUND_SECONDS: u64 = 120;
/// The release's one observation walk happens inside the pool lock, so it is
/// bounded well below [`POOL_LOCK_BOUND_SECONDS`]: a walk that runs out leaves
/// the slot unrecorded, which the next admission charges conservatively.
pub(super) const RELEASE_WALK_MAX_ELAPSED_MS: u64 = 10_000;
const POOL_LOCK_POLL: Duration = Duration::from_millis(10);

/// The latest instant a pool-lock wait started at `now` may last, and what
/// bounds it for the message. A command whose admission window is still open
/// is held to that window; otherwise the wait gets [`POOL_LOCK_BOUND_SECONDS`].
/// An expired window never refuses a wait by itself: a release after a long
/// build lands after its window has closed and must still be able to take the
/// lock. Never unbounded: a stale or unknown holder ends the wait with a
/// refusal naming what it waited on (oxide#325).
pub(super) fn pool_lock_deadline(now: Instant) -> (Instant, &'static str) {
    let default = now + Duration::from_secs(POOL_LOCK_BOUND_SECONDS);
    match crate::lease::admission_deadline() {
        Some(expires) if expires > now && expires < default => {
            (expires, "the admission budget expired")
        }
        _ => (default, "the pool-lock bound was reached"),
    }
}

/// Take the pool lock with a poll that stops at `deadline`. `holder` names
/// what the wait is on; it is read for the one progress line after
/// `notice_after` and again for a refusal.
#[allow(unsafe_code, reason = "Calls libc flock")]
fn wait_for_pool_lock(
    file: &File,
    notice_after: Option<Duration>,
    deadline: Instant,
    bound: &'static str,
    holder: impl Fn() -> String,
) -> Result<(), LeaseError> {
    let _timing = crate::timing::span(crate::timing::Phase::PoolLock);
    let started = Instant::now();
    let mut noticed = false;
    loop {
        // SAFETY: the descriptor stays open through this call and owns the lock on success.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            crate::timing::held_operation("wait", "pool lock", started.elapsed());
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        if !matches!(error.raw_os_error(), Some(libc::EWOULDBLOCK | libc::EINTR)) {
            return Err(LeaseError::Io(format!(
                "exclusive pool lock failed: {error}"
            )));
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(LeaseError::PoolLockTimeout(format!(
                "gave up waiting for the pool lock after {:.1}s: {bound}; {}",
                now.duration_since(started).as_secs_f64(),
                holder()
            )));
        }
        if !noticed && notice_after.is_some_and(|after| now.duration_since(started) >= after) {
            eprintln!("oxide: waiting for the pool lock ({})", holder());
            noticed = true;
        }
        std::thread::sleep(POOL_LOCK_POLL.min(deadline.saturating_duration_since(now)));
    }
}
