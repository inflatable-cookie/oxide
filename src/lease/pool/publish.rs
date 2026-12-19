//! Publishing pool files without holding the pool lock across a disk sync
//! (oxide#538).
//!
//! A sync can take minutes when the device is busy. So a write stages its temp
//! file under the lock, gives the lock up while the bytes reach disk, takes it
//! again, and renames only if no other writer published meanwhile. A changed
//! pool is [`LeaseError::LedgerMoved`]: nothing was published, and the entry
//! point decides again from the current ledger. The renames become durable in
//! [`Pool::finish`], after the last unlock and before the caller is answered.

use super::{
    admission_cost, check_control_writer, lock_pool_inner, pending, pool_lock_deadline, File,
    Instant, LeaseError, LockPhase, MetadataExt, Path, PathBuf, Pool, LEDGER_NAME, MANAGED_NAME,
};
use crate::lease::{io_error, stage_private_file, sync_directory, StagedFile};

/// Attempts an entry point always gets, however long its syncs took.
const MIN_ATTEMPTS: usize = 4;

/// What an open pool still owes the disk, and how it may pay.
pub(super) struct Syncs {
    /// Names this open when it takes the lock again.
    lock_phase: LockPhase,
    /// Another writer published while the lock was released for a sync.
    moved: bool,
    /// Sync without releasing the lock: the held-eviction journal is settled
    /// in one critical section.
    pub(super) under_lock: bool,
    /// Directories with renames that are not durable yet.
    directories: Vec<PathBuf>,
    /// The ledger's own rename is not durable yet.
    pub(super) ledger: bool,
}

impl Syncs {
    pub(super) const fn new(lock_phase: LockPhase) -> Self {
        Self {
            lock_phase,
            moved: false,
            under_lock: false,
            directories: Vec::new(),
            ledger: false,
        }
    }
}

/// One file's identity. The open descriptor pins the inode, so a replacement
/// cannot reuse its number.
struct Stamp {
    _file: File,
    identity: (u64, u64, i64, i64, u64),
}

impl Stamp {
    fn read(path: &Path) -> Result<Option<Self>, LeaseError> {
        use super::{OpenOptions, OpenOptionsExt};

        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
            .open(path)
        {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(io_error(error)),
        };
        let metadata = file.metadata().map_err(io_error)?;
        Ok(Some(Self {
            identity: (
                metadata.dev(),
                metadata.ino(),
                metadata.ctime(),
                metadata.ctime_nsec(),
                metadata.len(),
            ),
            _file: file,
        }))
    }
}

/// The files every pool decision is made from.
pub(super) struct Observed {
    ledger: Option<Stamp>,
    pending: Option<Stamp>,
}

impl Observed {
    pub(super) fn read(pool: &Path) -> Result<Self, LeaseError> {
        Ok(Self {
            ledger: Stamp::read(&pool.join(LEDGER_NAME))?,
            pending: Stamp::read(&pending::records_path(pool))?,
        })
    }

    /// Compared while `self` still pins the inodes it read.
    pub(super) fn still_current(&self, pool: &Path) -> Result<bool, LeaseError> {
        let now = Self::read(pool)?;
        let same = |before: &Option<Stamp>, after: &Option<Stamp>| {
            before.as_ref().map(|stamp| stamp.identity)
                == after.as_ref().map(|stamp| stamp.identity)
        };
        Ok(same(&self.ledger, &now.ledger) && same(&self.pending, &now.pending))
    }
}

/// Run one whole locked attempt again while other writers keep publishing
/// first. Each conflict means another command finished its write.
pub(super) fn until_current<T>(
    mut attempt: impl FnMut() -> Result<T, LeaseError>,
) -> Result<T, LeaseError> {
    let started = Instant::now();
    let (deadline, bound) = pool_lock_deadline(started);
    let mut attempts = 0;
    loop {
        match attempt() {
            Err(LeaseError::LedgerMoved) => attempts += 1,
            settled => return settled,
        }
        if attempts >= MIN_ATTEMPTS && Instant::now() >= deadline {
            return Err(LeaseError::PoolLockTimeout(format!(
                "the pool ledger kept changing for {:.1}s: {bound}",
                started.elapsed().as_secs_f64()
            )));
        }
    }
}

impl Pool {
    /// Run `slow` with the pool lock released, then take the lock back. An
    /// error other than `slow`'s own means this pool must not write again.
    fn unlocked(
        &mut self,
        slow: impl FnOnce() -> Result<(), LeaseError>,
    ) -> Result<(), LeaseError> {
        if self.syncs.under_lock {
            return slow();
        }
        let observed = Observed::read(&self.root)?;
        let mut paused = self.lock.take().ok_or(LeaseError::LedgerMoved)?.pause();
        let result = slow();
        // The caller may still have a record to withdraw, so retake the lock
        // even when the sync failed.
        paused.resume(lock_pool_inner(
            &self.root,
            self.syncs.lock_phase,
            false,
            true,
        )?);
        self.lock = Some(paused);
        if !observed.still_current(&self.root)? {
            self.syncs.moved = true;
            return Err(LeaseError::LedgerMoved);
        }
        check_control_writer(&self.root.join(MANAGED_NAME))?;
        result
    }

    /// Whether this pool still holds the lock and the ledger it read.
    pub(super) fn is_current(&self) -> bool {
        self.lock.is_some() && !self.syncs.moved
    }

    /// Have `directory` synced before the next ledger rename, or by
    /// [`Self::finish`] when there is none. A rename in it must be durable
    /// before a ledger that depends on it is.
    pub(super) fn sync_before_ledger(&mut self, directory: PathBuf) {
        if !self.syncs.directories.contains(&directory) {
            self.syncs.directories.push(directory);
        }
    }

    fn sync_staged(&mut self, staged: &StagedFile) -> Result<(), LeaseError> {
        let unsynced = std::mem::take(&mut self.syncs.directories);
        let _phase = admission_cost::front::span(admission_cost::front::Phase::Ledger);
        let synced = self.unlocked(|| {
            for directory in &unsynced {
                sync_directory(directory)?;
            }
            staged.sync()
        });
        if synced.is_err() {
            self.syncs.directories = unsynced;
        }
        synced
    }

    /// Replace the ledger with `bytes`. The rename itself becomes durable in
    /// [`Self::finish`], or before the next write that depends on it.
    pub(super) fn publish_ledger(&mut self, bytes: &[u8]) -> Result<(), LeaseError> {
        let staged = stage_private_file(&self.root.join(LEDGER_NAME), bytes)?;
        self.sync_staged(&staged)?;
        staged.publish()?;
        self.syncs.ledger = true;
        Ok(())
    }

    /// Record one decided eviction. It is durable before the ledger write that
    /// drops its row.
    pub(super) fn push_pending(
        &mut self,
        record: pending::PendingEviction,
    ) -> Result<(), LeaseError> {
        if let Some(staged) = pending::plan_push(&self.root, &self.config.store_id, record)? {
            self.sync_staged(&staged)?;
            staged.publish()?;
        }
        // Also for a record already there: its own writer may not have synced it.
        self.sync_before_ledger(self.root.join(MANAGED_NAME));
        Ok(())
    }

    /// Drop the hand-off records `settled` names.
    pub(super) fn remove_pending(
        &mut self,
        settled: &[pending::PendingEviction],
    ) -> Result<(), LeaseError> {
        match pending::plan_removal(&self.root, settled)? {
            pending::Removal::Nothing => return Ok(()),
            pending::Removal::Unlinked => {}
            pending::Removal::Rewrite(staged) => {
                self.sync_staged(&staged)?;
                staged.publish()?;
            }
        }
        self.sync_before_ledger(self.root.join(MANAGED_NAME));
        Ok(())
    }

    /// Release the pool lock, then make every rename this pool published
    /// durable. A caller reports success only after this returns `Ok`.
    pub(super) fn finish(&mut self) -> Result<(), LeaseError> {
        drop(self.lock.take());
        for directory in std::mem::take(&mut self.syncs.directories) {
            sync_directory(&directory)?;
        }
        self.sync_ledger()
    }

    /// Make the ledger's last rename durable now, for a later write that
    /// depends on it.
    pub(super) fn sync_ledger(&mut self) -> Result<(), LeaseError> {
        if std::mem::take(&mut self.syncs.ledger) {
            let _phase = admission_cost::front::span(admission_cost::front::Phase::Ledger);
            sync_directory(&self.root)?;
        }
        Ok(())
    }
}
