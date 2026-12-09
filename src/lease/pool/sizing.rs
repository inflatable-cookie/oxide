//! Resumable bounded sizing walks for unrecorded idle slots.
//!
//! A single bounded walk (`walk_slot_tree`) stops at `DEFAULT_MAX_ENTRIES` or
//! its elapsed deadline, which can leave a large idle slot permanently
//! unmeasured if every admission restarts from scratch. During out-of-lock
//! `prepare_sizes`, each pass streams `read_dir` entries in O(depth) memory
//! (never buffering or sorting a directory's entries in a `Vec`) and enforces
//! both the per-pass entry cap and elapsed deadline during enumeration and
//! metadata reads.
//!
//! Progress is checkpointed as an O(depth) DFS path stack of single segment
//! names in `<pool>/oxide-managed/sizing/<slot_id>.json`, bound to the exact
//! `(store_id, slot_id, incarnation, last_lease_id, root_dev, root_ino)`.
//! Because checkpoint size scales only with current path depth (not directory
//! width or subtree count), wide directories, large fan-outs, and deep trees
//! all resume cleanly across bounded passes without artificial frontier or
//! depth ceilings.

use super::{
    admission_cost, ensure_private_dir, fs, persist_private_file, read_private_file, MetadataExt,
    Path, PathBuf, SlotRecord, MANAGED_NAME,
};
use serde::{Deserialize, Serialize};
use std::time::Instant;

const SIZING_DIR: &str = "sizing";
const MAX_CHECKPOINT_BYTES: u64 = 4 * 1024 * 1024;
/// Check the wall-clock deadline every N skipped entries so skipping prior
/// entries in a very wide directory still respects the per-slot deadline.
const SKIP_DEADLINE_STRIDE: u64 = 64;

#[cfg(test)]
std::thread_local! {
    static MAX_ENTRIES_OVERRIDE: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
    static DEADLINE_MS_OVERRIDE: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

pub(super) fn pass_max_entries() -> u64 {
    #[cfg(test)]
    if let Some(limit) = MAX_ENTRIES_OVERRIDE.with(std::cell::Cell::get) {
        return limit;
    }
    crate::inventory::DEFAULT_MAX_ENTRIES
}

#[cfg(test)]
pub(super) fn deadline_override_ms() -> Option<u64> {
    DEADLINE_MS_OVERRIDE.with(std::cell::Cell::get)
}

#[cfg(test)]
pub(in crate::lease) fn with_pass_max_entries<T>(limit: u64, run: impl FnOnce() -> T) -> T {
    struct Guard(Option<u64>);
    impl Drop for Guard {
        fn drop(&mut self) {
            MAX_ENTRIES_OVERRIDE.with(|cell| cell.set(self.0));
        }
    }
    let previous = MAX_ENTRIES_OVERRIDE.with(|cell| cell.replace(Some(limit)));
    let _guard = Guard(previous);
    run()
}

#[cfg(test)]
pub(in crate::lease) fn with_pass_deadline_ms<T>(limit_ms: u64, run: impl FnOnce() -> T) -> T {
    struct Guard(Option<u64>);
    impl Drop for Guard {
        fn drop(&mut self) {
            DEADLINE_MS_OVERRIDE.with(|cell| cell.set(self.0));
        }
    }
    let previous = DEADLINE_MS_OVERRIDE.with(|cell| cell.replace(Some(limit_ms)));
    let _guard = Guard(previous);
    run()
}

/// One active directory on the O(depth) DFS stack.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DirFrame {
    /// Single directory entry name relative to its parent frame (`""` for the slot root).
    pub(super) name: String,
    /// Number of `read_dir` entries already processed in this directory.
    pub(super) next_index: u64,
    /// Directory `(ino, mtime_sec, mtime_nsec)` recorded when `next_index > 0`.
    /// If the directory changes between passes, the walk treats the checkpoint
    /// as stale rather than skipping or double-counting entries.
    #[serde(default)]
    pub(super) ino: u64,
    #[serde(default)]
    pub(super) mtime_sec: i64,
    #[serde(default)]
    pub(super) mtime_nsec: i64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct WalkProgress {
    pub(super) store_id: String,
    pub(super) slot_id: u64,
    pub(super) incarnation: u64,
    pub(super) last_lease_id: String,
    pub(super) root_dev: u64,
    pub(super) root_ino: u64,
    pub(super) accumulated_bytes: u64,
    pub(super) accumulated_entries: u64,
    pub(super) accumulated_files: u64,
    /// Active DFS path from the slot root (`stack[0].name == ""`) to the
    /// directory currently being streamed.
    pub(super) stack: Vec<DirFrame>,
}

impl WalkProgress {
    pub(super) fn fresh(store_id: &str, slot: &SlotRecord, root_identity: (u64, u64)) -> Self {
        Self {
            store_id: store_id.to_owned(),
            slot_id: slot.id,
            incarnation: slot.incarnation,
            last_lease_id: slot.last_lease_id.clone(),
            root_dev: root_identity.0,
            root_ino: root_identity.1,
            accumulated_bytes: 0,
            accumulated_entries: 0,
            accumulated_files: 0,
            stack: vec![DirFrame {
                name: String::new(),
                next_index: 0,
                ino: 0,
                mtime_sec: 0,
                mtime_nsec: 0,
            }],
        }
    }

    pub(super) fn matches(
        &self,
        store_id: &str,
        slot: &SlotRecord,
        root_identity: (u64, u64),
    ) -> bool {
        self.store_id == store_id
            && self.slot_id == slot.id
            && self.incarnation == slot.incarnation
            && self.last_lease_id == slot.last_lease_id
            && (self.root_dev, self.root_ino) == root_identity
            && !self.stack.is_empty()
    }
}

pub(super) enum WalkOutcome {
    Complete {
        logical_bytes: u64,
        entries: u64,
    },
    Partial {
        progress: WalkProgress,
        observed_bytes: u64,
    },
    Unreadable {
        observed_bytes: u64,
    },
}

fn checkpoint_dir(pool_root: &Path) -> PathBuf {
    pool_root.join(MANAGED_NAME).join(SIZING_DIR)
}

fn checkpoint_path(pool_root: &Path, slot_id: u64) -> PathBuf {
    checkpoint_dir(pool_root).join(format!("{slot_id}.json"))
}

pub(super) fn load_checkpoint(
    pool_root: &Path,
    store_id: &str,
    slot: &SlotRecord,
    root_identity: (u64, u64),
) -> Option<WalkProgress> {
    let path = checkpoint_path(pool_root, slot.id);
    let bytes = read_private_file(&path).ok()?;
    if bytes.len() as u64 > MAX_CHECKPOINT_BYTES {
        return None;
    }
    let progress: WalkProgress = serde_json::from_slice(&bytes).ok()?;
    progress
        .matches(store_id, slot, root_identity)
        .then_some(progress)
}

pub(super) fn save_checkpoint(pool_root: &Path, progress: &WalkProgress) {
    let dir = checkpoint_dir(pool_root);
    if ensure_private_dir(&dir).is_err() {
        return;
    }
    let Ok(bytes) = serde_json::to_vec(progress) else {
        return;
    };
    if bytes.len() as u64 > MAX_CHECKPOINT_BYTES {
        return;
    }
    let _ = persist_private_file(&checkpoint_path(pool_root, progress.slot_id), &bytes);
}

pub(super) fn remove_checkpoint(pool_root: &Path, slot_id: u64) {
    let _ = fs::remove_file(checkpoint_path(pool_root, slot_id));
}

pub(super) fn observed_record(
    slot: &SlotRecord,
    logical_bytes: u64,
    entries: u64,
) -> Option<serde_json::Value> {
    let at_ms = std::time::UNIX_EPOCH.elapsed().ok()?.as_millis();
    Some(serde_json::json!({
        "for_lease": slot.last_lease_id,
        "logical_bytes": logical_bytes,
        "entries": entries,
        "at_ms": u64::try_from(at_ms).ok()?,
    }))
}

fn stack_path(root: &Path, stack: &[DirFrame]) -> PathBuf {
    let mut path = root.to_path_buf();
    for frame in stack {
        if !frame.name.is_empty() {
            path.push(&frame.name);
        }
    }
    path
}

/// Advance a resumable bounded DFS walk of `path` by up to `max_entries` newly
/// processed entries and `deadline`. Streams `read_dir` in O(depth) memory
/// without buffering or sorting directory contents, never follows symlinks,
/// and never crosses mount boundaries.
pub(super) fn walk_slot_tree_resumable(
    path: &Path,
    mut progress: WalkProgress,
    deadline: Instant,
    max_entries: u64,
) -> WalkOutcome {
    #[cfg(test)]
    crate::storage::observe_pool_walk(crate::storage::PoolWalk::Measure(path.to_path_buf()));

    let _sizing = admission_cost::front::span(admission_cost::front::Phase::Sizing);
    if Instant::now() >= deadline {
        let observed_bytes = progress.accumulated_bytes;
        return WalkOutcome::Partial {
            progress,
            observed_bytes,
        };
    }
    let Ok(root) = fs::symlink_metadata(path) else {
        return WalkOutcome::Unreadable {
            observed_bytes: progress.accumulated_bytes,
        };
    };
    let Some(parent) = path.parent().and_then(|p| fs::symlink_metadata(p).ok()) else {
        return WalkOutcome::Unreadable {
            observed_bytes: progress.accumulated_bytes,
        };
    };
    if !root.is_dir()
        || !parent.is_dir()
        || parent.dev() != root.dev()
        || root.dev() != progress.root_dev
        || root.ino() != progress.root_ino
    {
        return WalkOutcome::Unreadable {
            observed_bytes: progress.accumulated_bytes,
        };
    }
    let device = root.dev();
    admission_cost::walked(1);
    let mut pass_entries = 0_u64;
    let mut pass_files = 0_u64;

    while !progress.stack.is_empty() {
        if pass_entries >= max_entries || Instant::now() >= deadline {
            admission_cost::counted_walk_entries(pass_entries, pass_files);
            let observed_bytes = progress.accumulated_bytes;
            return WalkOutcome::Partial {
                progress,
                observed_bytes,
            };
        }
        let full_dir = stack_path(path, &progress.stack);
        let Ok(dir_meta) = fs::symlink_metadata(&full_dir) else {
            admission_cost::counted_walk_entries(pass_entries, pass_files);
            return WalkOutcome::Unreadable {
                observed_bytes: progress.accumulated_bytes,
            };
        };
        if !dir_meta.is_dir() || dir_meta.dev() != device {
            admission_cost::counted_walk_entries(pass_entries, pass_files);
            return WalkOutcome::Unreadable {
                observed_bytes: progress.accumulated_bytes,
            };
        }
        let dir_ino = dir_meta.ino();
        let mtime_seconds = dir_meta.mtime();
        let mtime_nanos = dir_meta.mtime_nsec();
        let frame = progress.stack.last_mut().expect("non-empty stack");
        if frame.next_index > 0
            && (frame.ino != dir_ino
                || frame.mtime_sec != mtime_seconds
                || frame.mtime_nsec != mtime_nanos)
        {
            admission_cost::counted_walk_entries(pass_entries, pass_files);
            return WalkOutcome::Unreadable {
                observed_bytes: progress.accumulated_bytes,
            };
        }
        frame.ino = dir_ino;
        frame.mtime_sec = mtime_seconds;
        frame.mtime_nsec = mtime_nanos;
        let skip = frame.next_index;

        let Ok(read_dir) = fs::read_dir(&full_dir) else {
            admission_cost::counted_walk_entries(pass_entries, pass_files);
            return WalkOutcome::Unreadable {
                observed_bytes: progress.accumulated_bytes,
            };
        };

        let mut index = 0_u64;
        let mut descended = None;
        let mut hit_bound = false;

        for entry in read_dir {
            if index < skip {
                index += 1;
                if index.is_multiple_of(SKIP_DEADLINE_STRIDE) && Instant::now() >= deadline {
                    hit_bound = true;
                    break;
                }
                continue;
            }
            if pass_entries >= max_entries || Instant::now() >= deadline {
                hit_bound = true;
                break;
            }
            let Ok(entry) = entry else {
                admission_cost::counted_walk_entries(pass_entries, pass_files);
                return WalkOutcome::Unreadable {
                    observed_bytes: progress.accumulated_bytes,
                };
            };
            let child = entry.path();
            pass_entries += 1;
            progress.accumulated_entries = progress.accumulated_entries.saturating_add(1);
            index += 1;
            progress
                .stack
                .last_mut()
                .expect("non-empty stack")
                .next_index = index;

            let Ok(metadata) = fs::symlink_metadata(&child) else {
                admission_cost::counted_walk_entries(pass_entries, pass_files);
                return WalkOutcome::Unreadable {
                    observed_bytes: progress.accumulated_bytes,
                };
            };
            if metadata.is_symlink() || metadata.dev() != device {
                continue;
            }
            if metadata.is_dir() {
                let Ok(name) = entry.file_name().into_string() else {
                    admission_cost::counted_walk_entries(pass_entries, pass_files);
                    return WalkOutcome::Unreadable {
                        observed_bytes: progress.accumulated_bytes,
                    };
                };
                descended = Some(DirFrame {
                    name,
                    next_index: 0,
                    ino: 0,
                    mtime_sec: 0,
                    mtime_nsec: 0,
                });
                break;
            }
            pass_files = pass_files.saturating_add(1);
            progress.accumulated_files = progress.accumulated_files.saturating_add(1);
            progress.accumulated_bytes = progress.accumulated_bytes.saturating_add(metadata.len());
        }

        if let Some(child_frame) = descended {
            progress.stack.push(child_frame);
            continue;
        }
        if hit_bound {
            admission_cost::counted_walk_entries(pass_entries, pass_files);
            let observed_bytes = progress.accumulated_bytes;
            return WalkOutcome::Partial {
                progress,
                observed_bytes,
            };
        }
        // Directory finished completely; pop back to its parent.
        progress.stack.pop();
    }

    admission_cost::counted_walk_entries(pass_entries, pass_files);
    WalkOutcome::Complete {
        logical_bytes: progress.accumulated_bytes,
        entries: progress.accumulated_entries,
    }
}
