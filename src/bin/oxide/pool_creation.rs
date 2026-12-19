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

/// Take the exclusive creation lock for `pool`, bounded by the admission
/// window or the standard 120-second lock bound.
#[allow(unsafe_code, reason = "Calls libc getuid")]
pub(crate) fn lock(pool: &Path) -> Result<CreationLock, String> {
    let normalized: PathBuf = pool.components().collect();
    let hash = Sha256::digest(normalized.as_os_str().as_bytes());
    let directory = crate::config::Facts::from_env()
        .state_dir()?
        .join(LOCK_DIRECTORY);
    ensure_private_directory(&directory)?;
    let path = directory.join(format!("{}.lock", oxide_storage::lower_hex(&hash)));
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
    // SAFETY: getuid has no preconditions.
    let uid = unsafe { libc::getuid() };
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

#[allow(unsafe_code, reason = "Calls libc getuid")]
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
    // SAFETY: getuid has no preconditions.
    let uid = unsafe { libc::getuid() };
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
