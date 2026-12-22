//! Cleanup of a slot's stale-unit records (`<control>/units/<slot_id>.json`
//! and `<slot_id>.complete`, written by `cargo_prune`).
//!
//! Slot IDs are allocated in order from the ledger's `next_slot` and never
//! reused, so these records belong to exactly one slot for ever. Two paths
//! remove them:
//!
//! - [`remove_slot_records`] runs where Oxide itself retires a slot and knows
//!   its ID.
//! - [`sweep_removed_slots`] clears what the library's own capacity eviction,
//!   and older Oxide versions, left behind. A record's name is fixed by its
//!   slot ID, so the sweep never lists the directory: it probes slot IDs in
//!   order, from a saved position up to the ledger's `next_slot`, and removes
//!   the two record files of each ID that no ledger row holds. A slot created
//!   after the ledger read has an ID at or above `next_slot`, so it is never
//!   taken for a removed one. An unreadable ledger or an unparsable row
//!   deletes nothing, and a name that is not exactly a regular record file of
//!   a probed ID is never touched.
//!
//! Each sweep probes a bounded number of IDs, deletes a bounded number of
//! files and takes bounded time, then saves where the next one resumes. The
//! position is one number, so resuming costs nothing however large the
//! directory is, and a sweep always probes at least one ID, so every sweep
//! advances.

use crate::cargo_prune::UNITS_DIR;
use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Slot IDs one sweep probes.
const SWEEP_MAX_IDS: u64 = 1_024;
/// Records one sweep deletes.
const SWEEP_MAX_DELETIONS: usize = 256;
/// Time one sweep may take, past its first ID.
const SWEEP_MAX_ELAPSED: Duration = Duration::from_millis(100);
/// The sweep's resume position (the next slot ID to probe), kept beside the
/// records. Its name is not a record name, so no sweep deletes it.
const CURSOR_FILE: &str = ".sweep-cursor";

/// Bounds of one sweep, parameterized for tests.
#[derive(Clone, Copy)]
pub(crate) struct Limits {
    pub(crate) ids: u64,
    pub(crate) deletions: usize,
    pub(crate) elapsed: Duration,
}

impl Limits {
    pub(crate) const PRODUCTION: Self = Self {
        ids: SWEEP_MAX_IDS,
        deletions: SWEEP_MAX_DELETIONS,
        elapsed: SWEEP_MAX_ELAPSED,
    };
}

/// A canonical decimal slot ID: no sign, no leading zero, not zero.
fn canonical_slot_id(text: &str) -> Option<u64> {
    let id: u64 = text.parse().ok()?;
    (id != 0 && id.to_string() == text).then_some(id)
}

/// The units directory when it is a real directory this user owns.
fn owned_units_dir(control: &Path) -> Option<PathBuf> {
    let units = control.join(UNITS_DIR);
    let meta = fs::symlink_metadata(&units).ok()?;
    (meta.is_dir() && meta.uid() == crate::process::effective_uid()).then_some(units)
}

fn remove_if_present(path: &Path) {
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => crate::summary::eprint_warning(&format!(
            "cannot remove the stale-unit record {}: {error}",
            path.display()
        )),
    }
}

/// Remove the records of a slot Oxide just retired. A slot ID that is not
/// canonical decimal names nothing.
pub(crate) fn remove_slot_records(control: &Path, slot_id: &str) {
    let Some(id) = canonical_slot_id(slot_id) else {
        return;
    };
    let Some(units) = owned_units_dir(control) else {
        return;
    };
    remove_if_present(&units.join(format!("{id}.json")));
    remove_if_present(&units.join(format!("{id}.complete")));
}

/// One bounded sweep for the records of slots the ledger no longer holds.
/// Returns how many files it deleted. Status never calls this.
pub(crate) fn sweep_removed_slots(pool: &Path, control: &Path) -> usize {
    sweep_with(pool, control, Limits::PRODUCTION, || {})
}

/// Delete the record files of one removed slot, counting what went. A name
/// that is not a regular file (a symlink, a directory) stays.
fn sweep_id(units: &Path, id: u64) -> usize {
    let mut deleted = 0;
    for extension in ["json", "complete"] {
        let path = units.join(format!("{id}.{extension}"));
        if fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_file())
            && fs::remove_file(&path).is_ok()
        {
            deleted += 1;
        }
    }
    deleted
}

/// The sweep, with the moment between the ledger read and the first probe
/// exposed so a test can create a slot there.
pub(crate) fn sweep_with(
    pool: &Path,
    control: &Path,
    limits: Limits,
    after_ledger: impl FnOnce(),
) -> usize {
    let Some(units) = owned_units_dir(control) else {
        return 0;
    };
    let allowed = crate::budget::clamp(limits.elapsed);
    if allowed.is_zero() {
        return 0;
    }
    let started = Instant::now();
    // The ledger first: anything created after this read has an ID at or
    // above `next_slot`.
    let Ok(snapshot) = oxide_storage::lease::managed::snapshot(pool) else {
        return 0;
    };
    let mut live = BTreeSet::new();
    for slot in &snapshot.slots {
        match slot.slot_id.parse::<u64>() {
            Ok(id) => live.insert(id),
            // A row this sweep cannot read as an ID is not a ledger it can
            // trust to say what is absent.
            Err(_) => return 0,
        };
    }
    after_ledger();
    let start = read_cursor(&units).filter(|id| *id < snapshot.next_slot);
    let first = start.unwrap_or(1);
    let mut next = first;
    let mut probed = 0;
    let mut deleted = 0;
    // At least one ID per sweep, so a sweep that is out of time still moves
    // the position on.
    while next < snapshot.next_slot {
        if !live.contains(&next) {
            deleted += sweep_id(&units, next);
        }
        next += 1;
        probed += 1;
        if probed >= limits.ids || deleted >= limits.deletions || started.elapsed() >= allowed {
            break;
        }
    }
    // Past the last allocated ID the next sweep starts again from the first.
    let resume = (next < snapshot.next_slot).then_some(next);
    if resume != start {
        write_cursor(&units, resume);
    }
    deleted
}

/// The sweep's resume position. It is only a hint: a missing or unreadable
/// one starts from the first ID.
fn read_cursor(units: &Path) -> Option<u64> {
    use std::io::Read as _;
    use std::os::unix::fs::OpenOptionsExt;

    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(units.join(CURSOR_FILE))
        .ok()?;
    let mut text = String::new();
    file.take(32).read_to_string(&mut text).ok()?;
    canonical_slot_id(text.trim())
}

fn write_cursor(units: &Path, cursor: Option<u64>) {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt;

    let path = units.join(CURSOR_FILE);
    let Some(cursor) = cursor else {
        let _ = fs::remove_file(&path);
        return;
    };
    let written = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&path)
        .and_then(|mut file| file.write_all(cursor.to_string().as_bytes()));
    if written.is_err() {
        // A cursor that cannot be kept only restarts the next sweep.
        let _ = fs::remove_file(&path);
    }
}

#[cfg(test)]
mod tests {
    use super::canonical_slot_id;

    #[test]
    fn only_canonical_slot_ids_name_records() {
        assert_eq!(canonical_slot_id("7"), Some(7));
        assert_eq!(canonical_slot_id("1234"), Some(1234));
        for text in [
            "0",
            "07",
            "+7",
            "-1",
            "seven",
            "",
            "99999999999999999999999",
        ] {
            assert_eq!(canonical_slot_id(text), None, "{text:?}");
        }
    }
}
