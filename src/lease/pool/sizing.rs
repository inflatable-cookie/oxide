//! Resumable bounded sizing walks for unrecorded idle slots.
//!
//! A single bounded walk (`walk_slot_tree`) stops at `DEFAULT_MAX_ENTRIES` or
//! its elapsed deadline, which can leave a large idle slot permanently
//! unmeasured if every admission restarts from scratch. During out-of-lock
//! `prepare_sizes`, each pass reads directories in fixed 4 KiB kernel chunks
//! (`__getdirentries64` on macOS, `getdents64` on Linux) and resumes across
//! passes and child-directory returns with an O(1) `lseek(fd, seek_offset,
//! SEEK_SET)` — never buffering a directory into a `Vec`, never sorting, and
//! never replaying previously visited chunks.
//!
//! Progress is checkpointed as an O(depth) DFS path stack of single segment
//! names in `<pool>/oxide-managed/sizing/<slot_id>.json`, bound to the exact
//! `(store_id, slot_id, incarnation, last_lease_id, root_dev, root_ino)`.
//! Each frame records the directory's `(ino, mtime_sec, mtime_nsec)`; if a
//! directory changes between passes without a new lease generation, the walk
//! returns [`WalkOutcome::StaleCheckpoint`] so the caller removes the stale
//! checkpoint, discards its accumulated bytes, and restarts fresh.

use super::{
    admission_cost, ensure_private_dir, fs, persist_private_file, read_private_file, MetadataExt,
    Path, PathBuf, SlotRecord, MANAGED_NAME,
};
use serde::{Deserialize, Serialize};
use std::ffi::CString;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::time::Instant;

const SIZING_DIR: &str = "sizing";
const MAX_CHECKPOINT_BYTES: u64 = 4 * 1024 * 1024;
const DIR_CHUNK_BYTES: usize = 4096;

#[cfg(test)]
std::thread_local! {
    static MAX_ENTRIES_OVERRIDE: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
    static DEADLINE_MS_OVERRIDE: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
    static LAST_PASS_SKIPPED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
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
pub(in crate::lease) fn last_pass_skipped_entries() -> u64 {
    LAST_PASS_SKIPPED.with(std::cell::Cell::get)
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
    /// Kernel directory seek offset (`lseek(fd, seek_offset, SEEK_SET)`) of
    /// the current/next 4 KiB chunk. `0` starts at the beginning of the directory.
    #[serde(default)]
    pub(super) seek_offset: i64,
    /// Entries already processed inside the single 4 KiB chunk at `seek_offset`
    /// (bounded by one 4 KiB chunk, O(1)).
    #[serde(default)]
    pub(super) chunk_skip: u16,
    /// Whether `ino` / `mtime_*` have been recorded for this directory frame.
    #[serde(default)]
    pub(super) opened: bool,
    /// Directory `(ino, mtime_sec, mtime_nsec)` recorded when this frame was
    /// first opened. Any change between passes invalidates the checkpoint.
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
    /// directory currently being read.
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
                seek_offset: 0,
                chunk_skip: 0,
                opened: false,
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
    /// A checkpointed directory changed on disk between passes (or its seek
    /// cursor is no longer valid). Callers must delete the checkpoint, discard
    /// all prior accumulated bytes, and restart fresh.
    StaleCheckpoint,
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

struct DirStat {
    dev: u64,
    ino: u64,
    mtime_sec: i64,
    mtime_nsec: i64,
}

#[allow(
    unsafe_code,
    reason = "Opens a directory without following symlinks and inspects fstat/lseek"
)]
fn open_dir_at_offset(path: &Path, seek_offset: i64) -> std::io::Result<(OwnedFd, DirStat)> {
    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "NUL in path"))?;
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // SAFETY: `c_path` is a valid NUL-terminated path and `flags` are valid open(2) flags.
    let raw = unsafe { libc::open(c_path.as_ptr(), flags) };
    if raw < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `raw` is a newly opened owned file descriptor.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: `fd` is open and `stat` is writable.
    if unsafe { libc::fstat(fd.as_raw_fd(), stat.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `fstat` succeeded and initialized `stat`.
    let stat = unsafe { stat.assume_init() };
    if (stat.st_mode & libc::S_IFMT) != libc::S_IFDIR {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotADirectory,
            "not a directory",
        ));
    }
    if seek_offset != 0 {
        // SAFETY: `fd` is an open directory descriptor.
        if unsafe { libc::lseek(fd.as_raw_fd(), seek_offset, libc::SEEK_SET) } < 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    #[allow(
        clippy::unnecessary_cast,
        clippy::cast_sign_loss,
        reason = "dev_t/ino_t widths and signedness vary across Unix targets"
    )]
    let info = DirStat {
        dev: stat.st_dev as u64,
        ino: stat.st_ino as u64,
        mtime_sec: stat.st_mtime as i64,
        mtime_nsec: stat.st_mtime_nsec as i64,
    };
    Ok((fd, info))
}

struct DirChunk {
    names: Vec<String>,
    /// Per-entry next kernel seek offset when available (Linux `d_off`).
    next_offsets: Vec<i64>,
    /// Kernel seek offset after this entire chunk.
    chunk_end_offset: i64,
    eof: bool,
}

#[cfg(target_os = "macos")]
#[allow(
    unsafe_code,
    reason = "Calls macOS __getdirentries64 and lseek on an owned directory fd"
)]
fn read_dir_chunk(fd: &OwnedFd) -> std::io::Result<DirChunk> {
    extern "C" {
        fn __getdirentries64(
            fd: libc::c_int,
            buf: *mut libc::c_void,
            bufsize: libc::size_t,
            position: *mut libc::off_t,
        ) -> libc::ssize_t;
    }
    // macOS 64-bit `struct dirent` layout:
    //   0..8   d_ino (u64)
    //   8..16  d_seekoff (u64)
    //   16..18 d_reclen (u16)
    //   18..20 d_namlen (u16)
    //   20     d_type (u8)
    //   21..   d_name ([u8; d_namlen])
    const HEADER: usize = 21;
    let mut buf = [0_u8; DIR_CHUNK_BYTES];
    let mut basep: libc::off_t = 0;
    // SAFETY: `fd` is an open directory descriptor; `buf` and `basep` are valid writable buffers.
    let read = unsafe {
        __getdirentries64(
            fd.as_raw_fd(),
            buf.as_mut_ptr().cast(),
            buf.len(),
            &raw mut basep,
        )
    };
    if read < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let len = usize::try_from(read).unwrap_or(0);
    if len == 0 {
        return Ok(DirChunk {
            names: Vec::new(),
            next_offsets: Vec::new(),
            chunk_end_offset: 0,
            eof: true,
        });
    }
    // SAFETY: `fd` is an open directory descriptor.
    let end = unsafe { libc::lseek(fd.as_raw_fd(), 0, libc::SEEK_CUR) };
    if end < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let mut names = Vec::new();
    let mut offset = 0_usize;
    while offset < len {
        if offset + HEADER > len {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "truncated dirent header",
            ));
        }
        let reclen = usize::from(u16::from_ne_bytes([buf[offset + 16], buf[offset + 17]]));
        let namlen = usize::from(u16::from_ne_bytes([buf[offset + 18], buf[offset + 19]]));
        if reclen < HEADER || offset + reclen > len || HEADER + namlen > reclen {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "invalid dirent record length",
            ));
        }
        let raw_name = &buf[offset + HEADER..offset + HEADER + namlen];
        if raw_name != b"." && raw_name != b".." {
            let name = std::str::from_utf8(raw_name)
                .map_err(|_| {
                    std::io::Error::new(std::io::ErrorKind::InvalidData, "non-UTF-8 entry name")
                })?
                .to_owned();
            names.push(name);
        }
        offset += reclen;
    }
    Ok(DirChunk {
        names,
        next_offsets: Vec::new(),
        chunk_end_offset: end,
        eof: false,
    })
}

#[cfg(target_os = "linux")]
#[allow(
    unsafe_code,
    reason = "Calls Linux SYS_getdents64 on an owned directory fd"
)]
fn read_dir_chunk(fd: &OwnedFd) -> std::io::Result<DirChunk> {
    // Linux `struct linux_dirent64` layout:
    //   0..8   d_ino (u64)
    //   8..16  d_off (i64)
    //   16..18 d_reclen (u16)
    //   18     d_type (u8)
    //   19..   d_name (NUL-terminated)
    const HEADER: usize = 19;
    let mut buf = [0_u8; DIR_CHUNK_BYTES];
    // SAFETY: `fd` is an open directory descriptor and `buf` is writable for `buf.len()` bytes.
    let read = unsafe {
        libc::syscall(
            libc::SYS_getdents64,
            fd.as_raw_fd(),
            buf.as_mut_ptr(),
            buf.len(),
        )
    };
    if read < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let len = usize::try_from(read).unwrap_or(0);
    if len == 0 {
        return Ok(DirChunk {
            names: Vec::new(),
            next_offsets: Vec::new(),
            chunk_end_offset: 0,
            eof: true,
        });
    }
    let mut names = Vec::new();
    let mut next_offsets = Vec::new();
    let mut chunk_end_offset = 0_i64;
    let mut offset = 0_usize;
    while offset < len {
        if offset + HEADER > len {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "truncated linux_dirent64 header",
            ));
        }
        let d_off = i64::from_ne_bytes(
            buf[offset + 8..offset + 16]
                .try_into()
                .expect("8-byte d_off"),
        );
        let reclen = usize::from(u16::from_ne_bytes([buf[offset + 16], buf[offset + 17]]));
        if reclen < HEADER || offset + reclen > len {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "invalid linux_dirent64 record length",
            ));
        }
        let name_slice = &buf[offset + HEADER..offset + reclen];
        let nul = name_slice
            .iter()
            .position(|&byte| byte == 0)
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "unterminated linux_dirent64 name",
                )
            })?;
        let raw_name = &name_slice[..nul];
        chunk_end_offset = d_off;
        if raw_name != b"." && raw_name != b".." {
            let name = std::str::from_utf8(raw_name)
                .map_err(|_| {
                    std::io::Error::new(std::io::ErrorKind::InvalidData, "non-UTF-8 entry name")
                })?
                .to_owned();
            names.push(name);
            next_offsets.push(d_off);
        }
        offset += reclen;
    }
    Ok(DirChunk {
        names,
        next_offsets,
        chunk_end_offset,
        eof: false,
    })
}

fn advance_frame_after_entry(
    frame: &mut DirFrame,
    chunk: &DirChunk,
    chunk_start_offset: i64,
    entry_index: usize,
) {
    if let Some(&next_off) = chunk.next_offsets.get(entry_index) {
        frame.seek_offset = next_off;
        frame.chunk_skip = 0;
    } else if entry_index + 1 >= chunk.names.len() {
        frame.seek_offset = chunk.chunk_end_offset;
        frame.chunk_skip = 0;
    } else {
        frame.seek_offset = chunk_start_offset;
        frame.chunk_skip = u16::try_from(entry_index + 1).unwrap_or(u16::MAX);
    }
}

/// Advance a resumable bounded DFS walk of `path` by up to `max_entries` newly
/// processed entries and `deadline`. Uses O(1) kernel directory `lseek` and
/// fixed 4 KiB chunks so resuming never replays prior chunks, never buffers an
/// entire directory, never follows symlinks, and never crosses mount boundaries.
pub(super) fn walk_slot_tree_resumable(
    path: &Path,
    mut progress: WalkProgress,
    resumed_from_checkpoint: bool,
    deadline: Instant,
    max_entries: u64,
) -> WalkOutcome {
    #[cfg(test)]
    {
        crate::storage::observe_pool_walk(crate::storage::PoolWalk::Measure(path.to_path_buf()));
        LAST_PASS_SKIPPED.with(|cell| cell.set(0));
    }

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
            observed_bytes: if resumed_from_checkpoint {
                0
            } else {
                progress.accumulated_bytes
            },
        };
    };
    let Some(parent) = path.parent().and_then(|p| fs::symlink_metadata(p).ok()) else {
        return WalkOutcome::Unreadable {
            observed_bytes: if resumed_from_checkpoint {
                0
            } else {
                progress.accumulated_bytes
            },
        };
    };
    if !root.is_dir()
        || !parent.is_dir()
        || parent.dev() != root.dev()
        || root.dev() != progress.root_dev
        || root.ino() != progress.root_ino
    {
        return if resumed_from_checkpoint {
            WalkOutcome::StaleCheckpoint
        } else {
            WalkOutcome::Unreadable { observed_bytes: 0 }
        };
    }
    let device = root.dev();
    admission_cost::walked(1);
    let mut pass_entries = 0_u64;
    let mut pass_files = 0_u64;
    #[cfg(test)]
    let mut pass_skipped = 0_u64;

    while !progress.stack.is_empty() {
        if pass_entries >= max_entries || Instant::now() >= deadline {
            admission_cost::counted_walk_entries(pass_entries, pass_files);
            #[cfg(test)]
            LAST_PASS_SKIPPED.with(|cell| cell.set(pass_skipped));
            let observed_bytes = progress.accumulated_bytes;
            return WalkOutcome::Partial {
                progress,
                observed_bytes,
            };
        }

        let full_dir = stack_path(path, &progress.stack);
        let (seek_offset, was_opened, prev_ino, prev_seconds, prev_nanos) = {
            let frame = progress.stack.last().expect("non-empty stack");
            (
                frame.seek_offset,
                frame.opened,
                frame.ino,
                frame.mtime_sec,
                frame.mtime_nsec,
            )
        };
        let Ok((fd, dir_stat)) = open_dir_at_offset(&full_dir, seek_offset) else {
            admission_cost::counted_walk_entries(pass_entries, pass_files);
            #[cfg(test)]
            LAST_PASS_SKIPPED.with(|cell| cell.set(pass_skipped));
            return if was_opened || resumed_from_checkpoint {
                WalkOutcome::StaleCheckpoint
            } else {
                WalkOutcome::Unreadable {
                    observed_bytes: progress.accumulated_bytes,
                }
            };
        };
        if dir_stat.dev != device {
            admission_cost::counted_walk_entries(pass_entries, pass_files);
            #[cfg(test)]
            LAST_PASS_SKIPPED.with(|cell| cell.set(pass_skipped));
            return if was_opened || resumed_from_checkpoint {
                WalkOutcome::StaleCheckpoint
            } else {
                WalkOutcome::Unreadable {
                    observed_bytes: progress.accumulated_bytes,
                }
            };
        }
        if was_opened
            && (dir_stat.ino != prev_ino
                || dir_stat.mtime_sec != prev_seconds
                || dir_stat.mtime_nsec != prev_nanos)
        {
            admission_cost::counted_walk_entries(pass_entries, pass_files);
            #[cfg(test)]
            LAST_PASS_SKIPPED.with(|cell| cell.set(pass_skipped));
            return WalkOutcome::StaleCheckpoint;
        }
        {
            let frame = progress.stack.last_mut().expect("non-empty stack");
            frame.opened = true;
            frame.ino = dir_stat.ino;
            frame.mtime_sec = dir_stat.mtime_sec;
            frame.mtime_nsec = dir_stat.mtime_nsec;
        }

        // Stream consecutive 4 KiB chunks from this already-open directory fd
        // until EOF, descent into a child directory, or hitting the pass bound.
        let mut descended = None;
        let mut hit_bound = false;
        let mut finished_dir = false;

        loop {
            let (chunk_start_offset, skip_in_chunk) = {
                let frame = progress.stack.last().expect("non-empty stack");
                (frame.seek_offset, usize::from(frame.chunk_skip))
            };
            let Ok(chunk) = read_dir_chunk(&fd) else {
                admission_cost::counted_walk_entries(pass_entries, pass_files);
                #[cfg(test)]
                LAST_PASS_SKIPPED.with(|cell| cell.set(pass_skipped));
                return if was_opened || resumed_from_checkpoint {
                    WalkOutcome::StaleCheckpoint
                } else {
                    WalkOutcome::Unreadable {
                        observed_bytes: progress.accumulated_bytes,
                    }
                };
            };
            if chunk.eof {
                finished_dir = true;
                break;
            }
            if skip_in_chunk > chunk.names.len() {
                admission_cost::counted_walk_entries(pass_entries, pass_files);
                #[cfg(test)]
                LAST_PASS_SKIPPED.with(|cell| cell.set(pass_skipped));
                return WalkOutcome::StaleCheckpoint;
            }
            #[cfg(test)]
            {
                pass_skipped = pass_skipped.saturating_add(skip_in_chunk as u64);
            }

            if chunk.names.is_empty() || skip_in_chunk == chunk.names.len() {
                let frame = progress.stack.last_mut().expect("non-empty stack");
                frame.seek_offset = chunk.chunk_end_offset;
                frame.chunk_skip = 0;
                continue;
            }

            for (entry_index, name) in chunk.names.iter().enumerate().skip(skip_in_chunk) {
                if pass_entries >= max_entries || Instant::now() >= deadline {
                    hit_bound = true;
                    break;
                }
                let child = full_dir.join(name);
                pass_entries += 1;
                progress.accumulated_entries = progress.accumulated_entries.saturating_add(1);
                {
                    let frame = progress.stack.last_mut().expect("non-empty stack");
                    advance_frame_after_entry(frame, &chunk, chunk_start_offset, entry_index);
                }

                let Ok(metadata) = fs::symlink_metadata(&child) else {
                    admission_cost::counted_walk_entries(pass_entries, pass_files);
                    #[cfg(test)]
                    LAST_PASS_SKIPPED.with(|cell| cell.set(pass_skipped));
                    return if was_opened || resumed_from_checkpoint {
                        WalkOutcome::StaleCheckpoint
                    } else {
                        WalkOutcome::Unreadable {
                            observed_bytes: progress.accumulated_bytes,
                        }
                    };
                };
                if metadata.is_symlink() || metadata.dev() != device {
                    continue;
                }
                if metadata.is_dir() {
                    descended = Some(DirFrame {
                        name: name.clone(),
                        seek_offset: 0,
                        chunk_skip: 0,
                        opened: false,
                        ino: 0,
                        mtime_sec: 0,
                        mtime_nsec: 0,
                    });
                    break;
                }
                pass_files = pass_files.saturating_add(1);
                progress.accumulated_files = progress.accumulated_files.saturating_add(1);
                progress.accumulated_bytes =
                    progress.accumulated_bytes.saturating_add(metadata.len());
            }

            if descended.is_some() || hit_bound {
                break;
            }
        }

        if let Some(child_frame) = descended {
            progress.stack.push(child_frame);
            continue;
        }
        if hit_bound {
            admission_cost::counted_walk_entries(pass_entries, pass_files);
            #[cfg(test)]
            LAST_PASS_SKIPPED.with(|cell| cell.set(pass_skipped));
            let observed_bytes = progress.accumulated_bytes;
            return WalkOutcome::Partial {
                progress,
                observed_bytes,
            };
        }
        if finished_dir {
            progress.stack.pop();
        }
    }

    admission_cost::counted_walk_entries(pass_entries, pass_files);
    #[cfg(test)]
    LAST_PASS_SKIPPED.with(|cell| cell.set(pass_skipped));
    WalkOutcome::Complete {
        logical_bytes: progress.accumulated_bytes,
        entries: progress.accumulated_entries,
    }
}
