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
//!   and older Oxide versions, left behind. It deletes a record only when its
//!   slot ID is below the ledger's `next_slot` (the slot existed when the
//!   ledger was read) and no ledger row holds it. A slot created after that
//!   read has an ID at or above `next_slot`, so it is never taken for a
//!   removed one. An unreadable ledger, an unparsable row or an unfamiliar
//!   file name deletes nothing.
//!
//! The sweep works in bounded batches, so a directory with thousands of
//! leftovers empties over several commands and never stalls one.

use crate::cargo_prune::UNITS_DIR;
use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Directory entries one sweep looks at.
const SWEEP_MAX_SCANNED: usize = 65_536;
/// Records one sweep deletes.
const SWEEP_MAX_DELETIONS: usize = 256;
/// The sweep's resume position, kept beside the records. Its name is not a
/// record name, so no sweep deletes it.
const CURSOR_FILE: &str = ".sweep-cursor";
/// The largest resume position taken at face value.
const CURSOR_MAX: usize = 1 << 22;
/// Time one sweep may take.
const SWEEP_MAX_ELAPSED: Duration = Duration::from_millis(100);

/// Bounds of one sweep, parameterized for tests.
#[derive(Clone, Copy)]
pub(crate) struct Limits {
    pub(crate) scanned: usize,
    pub(crate) deletions: usize,
    pub(crate) elapsed: Duration,
}

impl Limits {
    pub(crate) const PRODUCTION: Self = Self {
        scanned: SWEEP_MAX_SCANNED,
        deletions: SWEEP_MAX_DELETIONS,
        elapsed: SWEEP_MAX_ELAPSED,
    };
}

/// The slot ID a record file name carries: canonical decimal, then `.json` or
/// `.complete`. Temporary files and anything else are not records.
fn record_slot_id(name: &str) -> Option<u64> {
    let (stem, extension) = name.rsplit_once('.')?;
    if !matches!(extension, "json" | "complete") {
        return None;
    }
    let id: u64 = stem.parse().ok()?;
    (id != 0 && id.to_string() == stem).then_some(id)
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
    let Some(id) = slot_id
        .parse::<u64>()
        .ok()
        .filter(|id| id.to_string() == slot_id)
    else {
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

/// The sweep, with the moment between the ledger read and the directory scan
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
    let Ok(mut entries) = fs::read_dir(&units) else {
        return 0;
    };
    // Entries the sweep keeps (live records, unknown names, symlinks, IDs not
    // yet allocated) sit in the same directory order every time, so a sweep
    // that always started at the front would revisit them and never reach
    // what lies past them. The cursor counts the entries a previous sweep
    // passed over and kept; this one skips that many and carries on.
    let start = read_cursor(&units);
    let mut retained = start;
    let mut reached_end = false;
    for _ in 0..start {
        if entries.next().is_none() {
            reached_end = true;
            break;
        }
    }
    let mut scanned = 0;
    let mut deleted = 0;
    while !reached_end
        && scanned < limits.scanned
        && deleted < limits.deletions
        && started.elapsed() < allowed
    {
        let Some(entry) = entries.next() else {
            reached_end = true;
            break;
        };
        scanned += 1;
        if stale_record(entry, snapshot.next_slot, &live) {
            deleted += 1;
        } else {
            retained += 1;
        }
    }
    // The end of the directory starts the next sweep from the front again.
    let next = if reached_end { 0 } else { retained };
    if next != start {
        write_cursor(&units, next);
    }
    deleted
}

/// Delete one entry when it is a regular record file of a removed slot.
fn stale_record(entry: io::Result<fs::DirEntry>, next_slot: u64, live: &BTreeSet<u64>) -> bool {
    let Ok(entry) = entry else {
        return false;
    };
    let name = entry.file_name();
    let Some(id) = name.to_str().and_then(record_slot_id) else {
        return false;
    };
    if id >= next_slot || live.contains(&id) {
        return false;
    }
    entry.file_type().is_ok_and(|kind| kind.is_file()) && fs::remove_file(entry.path()).is_ok()
}

/// The sweep's resume position. It is only a hint: a missing, unreadable or
/// absurd value starts from the front, and a wrong one skips some entries for
/// one cycle at most.
fn read_cursor(units: &Path) -> usize {
    use std::io::Read as _;
    use std::os::unix::fs::OpenOptionsExt;

    let Ok(file) = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(units.join(CURSOR_FILE))
    else {
        return 0;
    };
    let mut text = String::new();
    if file.take(32).read_to_string(&mut text).is_err() {
        return 0;
    }
    text.trim()
        .parse::<usize>()
        .ok()
        .filter(|cursor| *cursor <= CURSOR_MAX)
        .unwrap_or(0)
}

fn write_cursor(units: &Path, cursor: usize) {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt;

    let path = units.join(CURSOR_FILE);
    if cursor == 0 {
        let _ = fs::remove_file(&path);
        return;
    }
    let written = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&path)
        .and_then(|mut file| file.write_all(cursor.to_string().as_bytes()));
    if written.is_err() {
        // A cursor that cannot be kept only costs progress past the prefix.
        let _ = fs::remove_file(&path);
    }
}

#[cfg(test)]
mod tests {
    use super::record_slot_id;

    #[test]
    fn only_canonical_slot_records_are_recognised() {
        assert_eq!(record_slot_id("7.json"), Some(7));
        assert_eq!(record_slot_id("1234.complete"), Some(1234));
        for name in [
            "0.json",
            "07.json",
            "+7.json",
            "7.json.tmp-1-2",
            ".7.complete.tmp.99",
            "7.txt",
            "7",
            "seven.json",
            "99999999999999999999999.json",
            "-1.json",
        ] {
            assert_eq!(record_slot_id(name), None, "{name}");
        }
    }
}
