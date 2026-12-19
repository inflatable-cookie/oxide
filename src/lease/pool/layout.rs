//! Pool directory layout: preparing a new pool and refusing foreign or retired entries.

use super::lock::{pool_lock_held, wait_existing_pool_lock};
use super::{
    canonical_existing_dir, current_uid, fs, io_error, is_finder_metadata,
    is_tolerated_metadata_file, measurement_remaining, open_directory_at, read_config, read_ledger,
    unexpected_entry, AsFd, AsRawFd, BackingPaths, DirBuilderExt, File, LeaseError, MetadataExt,
    OpenOptions, OpenOptionsExt, OsStrExt, Path, PathBuf, PermissionsExt,
    BUDGET_BACKEND_DIRECTORY_V1, CONFIG_NAME, LOCK_NAME, MAX_PATH_BYTES, PAYLOAD_NAME, POOL_PLACE,
    VOLUME_BACKEND_APFS_V1,
};

const PREPARE_ATTEMPTS: usize = 8;

#[derive(Debug, Eq, PartialEq)]
enum InitDirectoryState {
    EmptyOrLock,
    Initialized,
    InProgress,
    Occupied,
}

pub(super) fn prepare_new_pool(pool: &Path) -> Result<PathBuf, LeaseError> {
    super::require_absolute(pool)?;
    if pool.as_os_str().as_bytes().len() > MAX_PATH_BYTES {
        return Err(LeaseError::InvalidInput("path is too long"));
    }
    for _ in 0..PREPARE_ATTEMPTS {
        match fs::symlink_metadata(pool) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() {
                    return Err(LeaseError::UnsafePath("symlinks are refused"));
                }
                if !metadata.file_type().is_dir() {
                    return Err(LeaseError::InvalidInput("pool must be a directory"));
                }
                if metadata.uid() != current_uid() {
                    return Err(LeaseError::UnsafePath(
                        "pool must be an owner-only directory",
                    ));
                }
                match inspect_init_directory(pool)? {
                    InitDirectoryState::EmptyOrLock => {
                        if metadata.permissions().mode() & 0o077 != 0 {
                            fs::set_permissions(pool, fs::Permissions::from_mode(0o700))
                                .map_err(io_error)?;
                        }
                        return canonical_existing_dir(pool, true);
                    }
                    InitDirectoryState::Initialized => {
                        return canonical_existing_dir(pool, true);
                    }
                    InitDirectoryState::InProgress => {
                        wait_existing_pool_lock(pool)?;
                    }
                    InitDirectoryState::Occupied => {
                        return Err(LeaseError::InvalidInput(
                            "init requires an empty pool directory",
                        ));
                    }
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let name = pool
                    .file_name()
                    .ok_or(LeaseError::InvalidInput("pool has no name"))?;
                let parent = pool
                    .parent()
                    .ok_or(LeaseError::InvalidInput("pool has no parent"))?;
                let parent = canonical_existing_dir(parent, false)?;
                let created = parent.join(name);
                // The mode is set at creation, never after it: a `create_dir`
                // followed by `set_permissions` leaves the umask-controlled mode
                // readable to others until the second call (oxide#337).
                let mut builder = fs::DirBuilder::new();
                builder.mode(0o700);
                match builder.create(&created) {
                    Ok(()) => {
                        crate::lease::sync_directory(&parent)?;
                        #[cfg(debug_assertions)]
                        test_pause("after-directory");
                        return canonical_existing_dir(&created, true);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(error) => return Err(io_error(error)),
                }
            }
            Err(error) => return Err(io_error(error)),
        }
    }
    Err(LeaseError::Io(
        "pool creation did not settle after concurrent changes".to_owned(),
    ))
}

/// Debug-only test handshake: pause a creator after its new pool directory
/// exists and before preparation returns it to the init lock.
#[cfg(debug_assertions)]
fn test_pause(phase: &str) {
    let Some(directory) = std::env::var_os("OXIDE_TEST_POOL_DIRECTORY_GATE").map(PathBuf::from)
    else {
        return;
    };
    if std::fs::write(directory.join(format!("{phase}.entered")), b"").is_err() {
        return;
    }
    let release = directory.join(format!("{phase}.release"));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
    while !release.exists() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

/// Classify an existing pool directory before preparation writes anything.
/// Empty, lock-only, initialized and a concurrent initializer's allowed
/// transient entries are distinct from an occupied foreign directory.
fn inspect_init_directory(pool: &Path) -> Result<InitDirectoryState, LeaseError> {
    for _ in 0..PREPARE_ATTEMPTS {
        let mut has_lock = false;
        let mut has_config = false;
        let mut progress = Vec::new();
        let mut vanished = false;
        for entry in fs::read_dir(pool).map_err(io_error)? {
            let entry = entry.map_err(io_error)?;
            let name = entry.file_name();
            if name == LOCK_NAME {
                let metadata = match fs::symlink_metadata(entry.path()) {
                    Ok(metadata) => metadata,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        vanished = true;
                        break;
                    }
                    Err(error) => return Err(io_error(error)),
                };
                if metadata.file_type().is_symlink() {
                    return Err(LeaseError::UnsafePath("symlinks are refused"));
                }
                if !metadata.file_type().is_file() || metadata.uid() != current_uid() {
                    return Err(LeaseError::InvalidInput(
                        "init requires an empty pool directory",
                    ));
                }
                has_lock = true;
            } else if name == CONFIG_NAME {
                has_config = true;
            } else {
                progress.push(name);
            }
        }
        if vanished {
            continue;
        }
        if has_config {
            if !has_lock {
                return Ok(InitDirectoryState::Occupied);
            }
            match fs::symlink_metadata(pool.join(CONFIG_NAME)) {
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(io_error(error)),
            }
            if read_config(pool).is_err() {
                return Ok(InitDirectoryState::Occupied);
            }
            if read_ledger(pool).is_ok() {
                return Ok(InitDirectoryState::Initialized);
            }
            if pool_lock_held(pool)? {
                return Ok(InitDirectoryState::InProgress);
            }
            continue;
        }
        if progress.is_empty() {
            return Ok(InitDirectoryState::EmptyOrLock);
        }
        let in_progress_shape = has_lock
            && progress.iter().all(|name| {
                name == PAYLOAD_NAME
                    || name
                        .to_str()
                        .is_some_and(|name| name.starts_with("ledger.tmp-"))
            });
        if in_progress_shape {
            if pool_lock_held(pool)? {
                return Ok(InitDirectoryState::InProgress);
            }
            continue;
        }
        return Ok(InitDirectoryState::Occupied);
    }
    Ok(InitDirectoryState::Occupied)
}

/// Check the creator's held leaf and the complete prepared shape under the init lock.
#[allow(unsafe_code, reason = "Calls libc openat")]
pub(super) fn verify_scratch_initializer(
    pool: &Path,
    leaf: &File,
    expected: &[u8],
    locked: bool,
) -> Result<(), LeaseError> {
    use std::io::Read;
    use std::os::fd::FromRawFd;
    let incomplete =
        || LeaseError::InvalidInput("scratch-incomplete: prepared pool requires operator cleanup");
    if expected.len() > 16384 {
        return Err(incomplete());
    }
    let current = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(pool)
        .map_err(|_| incomplete())?;
    let held_meta = leaf.metadata().map_err(|_| incomplete())?;
    let meta = current.metadata().map_err(|_| incomplete())?;
    if !meta.is_dir()
        || meta.uid() != current_uid()
        || meta.mode() & 0o7777 != 0o700
        || (meta.dev(), meta.ino()) != (held_meta.dev(), held_meta.ino())
    {
        return Err(incomplete());
    }
    let directory = open_directory_at(current.as_fd(), c".").map_err(|_| incomplete())?;
    let names = crate::fs_util::directory_names(directory, 3).map_err(|_| incomplete())?;
    let has_managed = names.iter().any(|n| n.as_c_str() == c"oxide-managed");
    let has_lock = names.iter().any(|n| n.as_c_str() == c"lock");
    if !has_managed || names.len() != 1 + usize::from(has_lock) || (locked && !has_lock) {
        return Err(incomplete());
    }
    let managed = open_directory_at(current.as_fd(), c"oxide-managed").map_err(|_| incomplete())?;
    let managed_names =
        crate::fs_util::directory_names(managed.try_clone().map_err(|_| incomplete())?, 2)
            .map_err(|_| incomplete())?;
    if managed_names.len() != 1 || managed_names[0].as_c_str() != c"scratch.json" {
        return Err(incomplete());
    }
    let raw = unsafe {
        libc::openat(
            managed.as_raw_fd(),
            c"scratch.json".as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if raw < 0 {
        return Err(incomplete());
    }
    let file = unsafe { File::from_raw_fd(raw) };
    let binding_meta = file.metadata().map_err(|_| incomplete())?;
    if !binding_meta.is_file() || binding_meta.uid() != current_uid() || binding_meta.len() > 16384
    {
        return Err(incomplete());
    }
    let mut bytes = Vec::new();
    file.take(16385)
        .read_to_end(&mut bytes)
        .map_err(|_| incomplete())?;
    if bytes != expected {
        return Err(incomplete());
    }
    Ok(())
}

/// Empty, or only the CLI's leftover `lock` from a failed init.
pub(super) fn refuse_occupied_init_directory(pool: &Path) -> Result<(), LeaseError> {
    let mut leftover_lock = false;
    for entry in fs::read_dir(pool).map_err(io_error)? {
        let entry = entry.map_err(io_error)?;
        let name = entry.file_name();
        if leftover_lock || name != LOCK_NAME {
            return Err(LeaseError::InvalidInput(
                "init requires an empty pool directory",
            ));
        }
        let metadata = fs::symlink_metadata(entry.path()).map_err(io_error)?;
        if metadata.file_type().is_symlink() {
            return Err(LeaseError::UnsafePath("symlinks are refused"));
        }
        if !metadata.file_type().is_file() || metadata.uid() != current_uid() {
            return Err(LeaseError::InvalidInput(
                "init requires an empty pool directory",
            ));
        }
        leftover_lock = true;
    }
    Ok(())
}

/// Read-only, before the pool lock is created or taken: a pool holding the
/// retired image or receipt, or whose config records any backend but the
/// two current ones, refuses untouched. A missing config is left to the
/// locked read, which waits for a concurrent creation.
pub(super) fn refuse_retired_image_pool(pool: &Path) -> Result<(), LeaseError> {
    let paths = BackingPaths::under(pool);
    if paths.image.symlink_metadata().is_ok() || paths.receipt.symlink_metadata().is_ok() {
        return Err(LeaseError::BackingMismatch);
    }
    if pool.join(CONFIG_NAME).symlink_metadata().is_err() {
        return Ok(());
    }
    let config = read_config(pool)?;
    if config.backend == BUDGET_BACKEND_DIRECTORY_V1 || config.backend == VOLUME_BACKEND_APFS_V1 {
        Ok(())
    } else {
        Err(LeaseError::BackingMismatch)
    }
}

/// `lstat` of a pool control entry that the listing just named. `NotFound`
/// means the entry was renamed away or removed in between: a ledger writer
/// renames its `ledger.tmp-*` onto `ledger.json`, and Finder removes its
/// metadata files. The caller skips such an entry. Every other error refuses.
fn listed_control_entry(path: &Path) -> Result<Option<fs::Metadata>, LeaseError> {
    let metadata = fs::symlink_metadata(path);
    match metadata {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(io_error(error)),
    }
}

pub(super) fn refuse_foreign_pool_entries(pool: &Path) -> Result<(), LeaseError> {
    refuse_foreign_pool_entries_before(pool, None)
}

pub(super) fn refuse_foreign_pool_entries_before(
    pool: &Path,
    deadline: Option<std::time::Instant>,
) -> Result<(), LeaseError> {
    if let Some(deadline) = deadline {
        measurement_remaining(deadline)?;
    }
    let device = fs::symlink_metadata(pool).map_err(io_error)?.dev();
    for entry in fs::read_dir(pool).map_err(io_error)? {
        if let Some(deadline) = deadline {
            measurement_remaining(deadline)?;
        }
        let entry = entry.map_err(io_error)?;
        let name = entry.file_name();
        if is_finder_metadata(&name) {
            // Control-directory bytes, like config and ledger: not payload.
            let Some(metadata) = listed_control_entry(&entry.path())? else {
                continue;
            };
            if !is_tolerated_metadata_file(&metadata, device) {
                return Err(unexpected_entry(POOL_PLACE, &name));
            }
            continue;
        }
        let text = name.to_string_lossy();
        let allowed = matches!(
            text.as_ref(),
            super::CONFIG_NAME
                | super::LEDGER_NAME
                | super::LOCK_NAME
                | super::IMAGE_NAME
                | super::RECEIPT_NAME
                | super::PAYLOAD_NAME
                | super::MANAGED_NAME
        ) || text.starts_with("ledger.tmp-");
        if !allowed {
            return Err(unexpected_entry(POOL_PLACE, &name));
        }
        let Some(metadata) = listed_control_entry(&entry.path())? else {
            continue;
        };
        if metadata.file_type().is_symlink() {
            return Err(LeaseError::UnsafePath("symlinks are refused"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_fixture::TempDir;

    #[test]
    fn an_active_initializer_is_in_progress_while_an_idle_one_is_occupied() {
        use std::os::unix::fs::DirBuilderExt;

        let root = TempDir::new("layout-init-state").expect("temp fixture");
        let pool = root.path().join("pool");
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&pool)
            .expect("pool dir");
        let guard = super::super::lock::lock_pool(&pool, super::super::lock::LockPhase::Initialize)
            .expect("hold init lock");
        fs::DirBuilder::new()
            .mode(0o700)
            .create(pool.join(PAYLOAD_NAME))
            .expect("payload dir");
        assert_eq!(
            inspect_init_directory(&pool).expect("inspect"),
            InitDirectoryState::InProgress
        );
        drop(guard);
        assert_eq!(
            inspect_init_directory(&pool).expect("inspect"),
            InitDirectoryState::Occupied
        );
    }
}
