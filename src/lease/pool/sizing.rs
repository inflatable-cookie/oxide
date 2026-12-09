//! Resumable bounded sizing walks for unrecorded idle slots.
//!
//! A single bounded walk (`walk_slot_tree`) stops at `DEFAULT_MAX_ENTRIES` or
//! its elapsed deadline, which can leave a large idle slot permanently
//! unmeasured if every admission restarts from scratch. During out-of-lock
//! `prepare_sizes`, each pass walks up to `pass_max_entries()` entries within
//! its per-slot deadline and persists its unvisited directory frontier in
//! `<pool>/oxide-managed/sizing/<slot_id>.json`, bound to the exact
//! `(store_id, slot_id, incarnation, last_lease_id, root_dev, root_ino)`.
//!
//! Subsequent fresh-slot admissions resume from that checkpoint under an
//! exclusive Barge hold until the walk completes and records the exact size in
//! the ledger. Partial checkpoints also provide a real observed lower bound
//! (`accumulated_bytes`) for admission accounting.

use super::{
    admission_cost, ensure_private_dir, fs, persist_private_file, read_private_file, MetadataExt,
    Path, PathBuf, SlotRecord, MANAGED_NAME,
};
use serde::{Deserialize, Serialize};
use std::time::Instant;

const SIZING_DIR: &str = "sizing";
const MAX_CHECKPOINT_BYTES: u64 = 4 * 1024 * 1024;
const MAX_PENDING_DIRS: usize = 65_536;
const RESUMABLE_MAX_DEPTH: usize = 256;

#[cfg(test)]
std::thread_local! {
    static MAX_ENTRIES_OVERRIDE: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

pub(super) fn pass_max_entries() -> u64 {
    #[cfg(test)]
    if let Some(limit) = MAX_ENTRIES_OVERRIDE.with(std::cell::Cell::get) {
        return limit;
    }
    crate::inventory::DEFAULT_MAX_ENTRIES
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
    /// Unvisited directories relative to the slot root (`""` is the root).
    pub(super) pending_dirs: Vec<String>,
    /// When the top of `pending_dirs` was interrupted mid-directory, the last
    /// completed entry name in sorted order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) resume_after: Option<String>,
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
            pending_dirs: vec![String::new()],
            resume_after: None,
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

/// Advance a resumable bounded walk of `path` by up to `max_entries` entries
/// and `deadline`. Never follows symlinks or crosses mount boundaries.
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

    while let Some(rel_dir) = progress.pending_dirs.pop() {
        if pass_entries >= max_entries || Instant::now() >= deadline {
            progress.pending_dirs.push(rel_dir);
            admission_cost::counted_walk_entries(pass_entries, pass_files);
            let observed_bytes = progress.accumulated_bytes;
            return WalkOutcome::Partial {
                progress,
                observed_bytes,
            };
        }
        let depth = if rel_dir.is_empty() {
            0
        } else {
            rel_dir.split('/').count()
        };
        if depth > RESUMABLE_MAX_DEPTH {
            admission_cost::counted_walk_entries(pass_entries, pass_files);
            return WalkOutcome::Unreadable {
                observed_bytes: progress.accumulated_bytes,
            };
        }
        let full_dir = if rel_dir.is_empty() {
            path.to_path_buf()
        } else {
            path.join(&rel_dir)
        };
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
        let Ok(read_dir) = fs::read_dir(&full_dir) else {
            admission_cost::counted_walk_entries(pass_entries, pass_files);
            return WalkOutcome::Unreadable {
                observed_bytes: progress.accumulated_bytes,
            };
        };
        let mut entries = Vec::new();
        for entry in read_dir {
            let Ok(entry) = entry else {
                admission_cost::counted_walk_entries(pass_entries, pass_files);
                return WalkOutcome::Unreadable {
                    observed_bytes: progress.accumulated_bytes,
                };
            };
            let Ok(name) = entry.file_name().into_string() else {
                admission_cost::counted_walk_entries(pass_entries, pass_files);
                return WalkOutcome::Unreadable {
                    observed_bytes: progress.accumulated_bytes,
                };
            };
            entries.push((name, entry.path()));
        }
        entries.sort_unstable_by(|left, right| left.0.cmp(&right.0));

        let resume_after = progress.resume_after.take();
        let mut last_completed = resume_after.clone();
        let mut child_dirs = Vec::new();
        let mut interrupted = false;

        for (name, child) in entries {
            if let Some(after) = resume_after.as_deref() {
                if name.as_str() <= after {
                    continue;
                }
            }
            if pass_entries >= max_entries || Instant::now() >= deadline {
                interrupted = true;
                break;
            }
            pass_entries += 1;
            progress.accumulated_entries = progress.accumulated_entries.saturating_add(1);
            let Ok(metadata) = fs::symlink_metadata(&child) else {
                admission_cost::counted_walk_entries(pass_entries, pass_files);
                return WalkOutcome::Unreadable {
                    observed_bytes: progress.accumulated_bytes,
                };
            };
            if metadata.is_symlink() || metadata.dev() != device {
                last_completed = Some(name);
                continue;
            }
            if metadata.is_dir() {
                if depth + 1 > RESUMABLE_MAX_DEPTH {
                    admission_cost::counted_walk_entries(pass_entries, pass_files);
                    return WalkOutcome::Unreadable {
                        observed_bytes: progress.accumulated_bytes,
                    };
                }
                let child_rel = if rel_dir.is_empty() {
                    name.clone()
                } else {
                    format!("{rel_dir}/{name}")
                };
                child_dirs.push(child_rel);
            } else {
                pass_files = pass_files.saturating_add(1);
                progress.accumulated_files = progress.accumulated_files.saturating_add(1);
                progress.accumulated_bytes =
                    progress.accumulated_bytes.saturating_add(metadata.len());
            }
            last_completed = Some(name);
        }

        progress.pending_dirs.extend(child_dirs);
        if interrupted {
            progress.pending_dirs.push(rel_dir);
            progress.resume_after = last_completed;
            admission_cost::counted_walk_entries(pass_entries, pass_files);
            if progress.pending_dirs.len() > MAX_PENDING_DIRS {
                return WalkOutcome::Unreadable {
                    observed_bytes: progress.accumulated_bytes,
                };
            }
            let observed_bytes = progress.accumulated_bytes;
            return WalkOutcome::Partial {
                progress,
                observed_bytes,
            };
        }
        if progress.pending_dirs.len() > MAX_PENDING_DIRS {
            admission_cost::counted_walk_entries(pass_entries, pass_files);
            return WalkOutcome::Unreadable {
                observed_bytes: progress.accumulated_bytes,
            };
        }
    }

    admission_cost::counted_walk_entries(pass_entries, pass_files);
    WalkOutcome::Complete {
        logical_bytes: progress.accumulated_bytes,
        entries: progress.accumulated_entries,
    }
}
