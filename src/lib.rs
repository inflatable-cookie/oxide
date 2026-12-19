//! Budget-only build-slot leases and read-only target inventory for the `oxide` front door.

#[cfg(all(test, unix))]
mod test_fs;

#[cfg(test)]
mod test_fixture;

#[cfg(test)]
#[path = "test_fixture_tests.rs"]
mod test_fixture_tests;

#[cfg(unix)]
#[doc(hidden)]
pub mod lock_retry;

/// Opt-in diagnostics for lease closeout.
pub mod release_trace;

/// Opt-in per-phase wall timing for one command.
pub mod timing;

/// Named disk syncs, so a long lock hold can say which one it waited on.
#[doc(hidden)]
pub mod disk_sync;

/// Bounded read-only inventory of one explicitly selected target directory.
#[cfg(unix)]
pub mod inventory;

/// Same-user leases over exclusive slots in a budget-only pool.
#[cfg(unix)]
pub mod lease;

/// Internal directory reads and safe diagnostic names; deletion is Barge's.
#[cfg(unix)]
mod fs_util;
#[doc(hidden)]
pub use fs_util::directory_names;

/// Barge-backed storage authority: volumes, areas, marked roots, holds, pins,
/// pruning, trash and scratch. The one place Oxide declares its areas and
/// supplies Barge's platform seam.
#[cfg(unix)]
pub mod storage;

/// Identity, descriptor binding and flush of a removable APFS volume for the
/// `apfs-volume-v1` pool backend.
#[cfg(unix)]
pub mod volume;

/// Encode bytes as lowercase hexadecimal, including leading zeroes.
#[doc(hidden)]
#[must_use]
pub fn lower_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut value = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        value.push(char::from(HEX[usize::from(byte >> 4)]));
        value.push(char::from(HEX[usize::from(byte & 0xf)]));
    }
    value
}
