//! Per-pool-path first-creation coordination in the account state directory.
//!
//! A pool leaf or directory exists before its binding, host record, config or
//! ledger is complete. Openers coordinate through one advisory flock keyed by
//! the normalized pool path, held across the creator's leaf, binding, record
//! and initialization. A dead creator releases the kernel lock at once, so an
//! abandoned incomplete leaf still refuses without waiting for a timeout.

use sha2::{Digest, Sha256};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

const LOCK_DIRECTORY: &str = "pool-creation";

/// A held exclusive first-creation coordination lock. Dropping the guard
/// releases the kernel flock; the empty lock file stays for the next opener.
pub(crate) struct CreationLock {
    _file: File,
}

/// Whether the pool needs first-creation coordination before it is judged: an
/// absent path or one without a pool config may be mid-creation.
pub(crate) fn needed(pool: &Path) -> bool {
    match fs::symlink_metadata(pool) {
        Ok(_) => !pool.join("config.json").is_file(),
        Err(_) => true,
    }
}

fn lock_path(pool: &Path) -> Result<PathBuf, String> {
    let normalized = normalized_pool_path(pool);
    let hash = Sha256::digest(normalized.as_os_str().as_bytes());
    Ok(crate::config::Facts::from_env()
        .state_dir()?
        .join(LOCK_DIRECTORY)
        .join(format!("{}.lock", oxide_storage::lower_hex(&hash))))
}

/// Resolve the deepest existing ancestor so spellings through a symlinked
/// parent coordinate on one lock key even before the pool path exists.
fn normalized_pool_path(pool: &Path) -> PathBuf {
    let mut existing = pool.to_path_buf();
    let mut tail = Vec::new();
    loop {
        if let Ok(mut canonical) = fs::canonicalize(&existing) {
            for part in tail.iter().rev() {
                canonical.push(part);
            }
            return canonical;
        }
        let Some(name) = existing.file_name().map(std::ffi::OsStr::to_os_string) else {
            break;
        };
        tail.push(name);
        if !existing.pop() {
            break;
        }
    }
    pool.components().collect()
}

/// Take the exclusive creation lock for `pool`, bounded by the admission
/// window or the standard 120-second lock bound.
pub(crate) fn lock(pool: &Path) -> Result<CreationLock, String> {
    let path = lock_path(pool)?;
    let directory = path
        .parent()
        .ok_or_else(|| "pool creation lock has no parent directory".to_owned())?;
    ensure_private_directory(directory)?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(&path)
        .map_err(|error| format!("cannot open pool creation lock {}: {error}", path.display()))?;
    let metadata = file.metadata().map_err(|error| {
        format!(
            "cannot inspect pool creation lock {}: {error}",
            path.display()
        )
    })?;
    let uid = current_uid();
    if !metadata.is_file()
        || metadata.uid() != uid
        || metadata.mode() & 0o077 != 0
        || metadata.nlink() != 1
    {
        return Err(format!(
            "pool creation lock {} must be an owner-only regular file",
            path.display()
        ));
    }
    crate::budget::lock(&file, "pool creation")?;
    Ok(CreationLock { _file: file })
}

/// Wait for an already-present creation lock held by another opener without
/// creating state. Returns whether a held lock was waited for. Missing or
/// unreadable state is treated as no active creator so an ordinary refusal is
/// never replaced by a coordination error.
pub(crate) fn wait_if_active(pool: &Path) -> Result<bool, String> {
    let Ok(path) = lock_path(pool) else {
        return Ok(false);
    };
    let Ok(file) = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(&path)
    else {
        return Ok(false);
    };
    let Ok(metadata) = file.metadata() else {
        return Ok(false);
    };
    let uid = current_uid();
    if !metadata.is_file()
        || metadata.uid() != uid
        || metadata.mode() & 0o077 != 0
        || metadata.nlink() != 1
    {
        return Ok(false);
    }
    match crate::store::flock_nonblocking(&file) {
        Ok(false) => {}
        Ok(true) | Err(_) => return Ok(false),
    }
    crate::budget::lock(&file, "pool creation")?;
    Ok(true)
}

#[allow(unsafe_code, reason = "Calls libc getuid")]
fn current_uid() -> u32 {
    // SAFETY: getuid has no preconditions.
    unsafe { libc::getuid() }
}

fn ensure_private_directory(directory: &Path) -> Result<(), String> {
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(directory)
        .map_err(|error| {
            format!(
                "cannot create pool creation directory {}: {error}",
                directory.display()
            )
        })?;
    let metadata = fs::symlink_metadata(directory).map_err(|error| {
        format!(
            "cannot inspect pool creation directory {}: {error}",
            directory.display()
        )
    })?;
    let uid = current_uid();
    if !metadata.file_type().is_dir()
        || metadata.file_type().is_symlink()
        || metadata.uid() != uid
        || metadata.mode() & 0o077 != 0
    {
        return Err(format!(
            "pool creation directory {} must be owner-only",
            directory.display()
        ));
    }
    Ok(())
}
