//! Warm-slot cleanup for Kache 2.5.0's managed incremental graph layout.

use super::{
    is_owned_dir, is_owned_regular, open_child_verified_dir, open_relative_verified_dir,
    open_verified_dir, stat_mtime, verify_tree, Limits, SafeDir, WalkBudget,
};
use serde::{Deserialize, Serialize};
use std::ffi::{CStr, CString};
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const IDLE: Duration = Duration::from_hours(4);
const MAX_ELAPSED: Duration = Duration::from_millis(150);
const MAX_ENTRIES: usize = 12_500;
const MAX_DELETIONS: usize = 64;
const VERSION_TIMEOUT: Duration = Duration::from_millis(40);
const GRAPH: &CStr = c"rustc";
const RETIRED: &CStr = c"rustc.oxide-retired";
const SEED: &CStr = c"worktree-seed-v1";
const CURSOR: &str = ".oxide-kache-prune-cursor";

#[derive(Default)]
pub(super) struct Usage {
    pub(super) entries: usize,
    pub(super) deleted: usize,
}

#[derive(Clone, Deserialize, Ord, PartialOrd, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Position {
    profile: String,
    unit: String,
}

pub(super) fn supported(build_dir: &Path, program: &Path) -> bool {
    let Some(program) = program.to_str() else {
        return false;
    };
    let timeout = crate::budget::clamp(VERSION_TIMEOUT);
    !timeout.is_zero()
        && crate::cargo_layout::profile_members(build_dir)
            .iter()
            .any(|member| member.join("incremental.kache-auto/v2").is_dir())
        && crate::describe::bounded_with_timeout(program, &["--version"], None, timeout)
            .is_ok_and(|output| output == b"kache 2.5.0\n")
}

pub(super) fn prune(build_dir: &Path, build_started: SystemTime, mut limits: Limits) -> Usage {
    limits.max_elapsed = limits.max_elapsed.min(MAX_ELAPSED);
    limits.max_entries = limits.max_entries.min(MAX_ENTRIES);
    limits.max_deletions = limits.max_deletions.min(MAX_DELETIONS);
    let started = Instant::now();
    if !crate::store::statfs(build_dir)
        .as_ref()
        .is_some_and(local_mount)
    {
        return Usage::default();
    }
    let euid = crate::process::effective_uid();
    let Some((root, dev)) = open_verified_dir(build_dir, euid) else {
        return Usage::default();
    };
    let mut profiles = crate::cargo_layout::profile_members(build_dir);
    profiles.sort_unstable();
    let after = read_cursor(&root, dev, euid);
    let profiles = profiles.into_iter().filter_map(|member| {
        let relative = member.strip_prefix(build_dir).ok()?.to_str()?;
        if after.as_ref().is_some_and(|after| {
            relative < after.profile.as_str() || relative == after.profile && after.unit == "~"
        }) {
            return None;
        }
        let member_fd = open_relative_verified_dir(&root, Path::new(relative), dev, euid)?;
        let auto = open_child_verified_dir(&member_fd, c"incremental.kache-auto", dev, euid)?;
        let version = open_child_verified_dir(&auto, c"v2", dev, euid)?;
        Some((relative.to_owned(), version))
    });
    let mut profiles = profiles.peekable();
    if profiles.peek().is_none() {
        if after.is_some() {
            let _ = root.unlink(c".oxide-kache-prune-cursor", false);
        }
        return Usage::default();
    }
    let Some(cutoff) = SystemTime::now()
        .checked_sub(IDLE)
        .zip(build_started.checked_sub(Duration::from_secs(1)))
        .map(|(idle, build)| idle.min(build))
    else {
        return Usage::default();
    };
    limits.max_elapsed = limits.max_elapsed.saturating_sub(started.elapsed());
    let mut sweep = Sweep {
        euid,
        dev,
        cutoff,
        budget: WalkBudget::new(limits),
        max_deletions: limits.max_deletions,
        deleted: 0,
    };
    let mut last = after.clone();
    let mut bounded = false;
    for (index, (profile, version)) in profiles.enumerate() {
        if index >= limits.max_profiles || sweep.budget.exhausted() {
            bounded = true;
            break;
        }
        if let Some(mut names) = version
            .names(limits.max_units + 1)
            .ok()
            .filter(|names| names.len() <= limits.max_units)
        {
            names.sort_unstable();
            if !sweep.profile(&profile, &version, names, after.as_ref(), &mut last) {
                bounded = true;
                break;
            }
        }
        last = Some(Position {
            profile,
            unit: "~".to_owned(),
        });
    }
    if bounded {
        if let Some(last) = last.as_ref().filter(|last| Some(*last) != after.as_ref()) {
            write_cursor(build_dir, &root, last, dev, euid);
        }
    } else if after.is_some() {
        let _ = root.unlink(c".oxide-kache-prune-cursor", false);
    }
    Usage {
        entries: sweep.budget.entries,
        deleted: sweep.deleted,
    }
}

struct Sweep {
    euid: u32,
    dev: u64,
    cutoff: SystemTime,
    budget: WalkBudget,
    max_deletions: usize,
    deleted: usize,
}

impl Sweep {
    fn profile(
        &mut self,
        profile: &str,
        version: &SafeDir,
        names: Vec<CString>,
        after: Option<&Position>,
        last: &mut Option<Position>,
    ) -> bool {
        for name in names {
            let Ok(key) = name.to_str() else {
                continue;
            };
            if !digest(key)
                || after.is_some_and(|after| profile == after.profile && key <= after.unit.as_str())
            {
                continue;
            }
            if self.deleted >= self.max_deletions
                || crate::process::received_signal().is_some()
                || !self.budget.take_unit()
                || !self.budget.take_entry()
            {
                return false;
            }
            // Even a graph too large to verify in one pass cannot block the
            // rest of the slot. It will be reconsidered after wrapping.
            *last = Some(Position {
                profile: profile.to_owned(),
                unit: key.to_owned(),
            });
            let _ = self.trim(version, &name, key);
        }
        true
    }

    fn trim(&mut self, version: &SafeDir, name: &CStr, key: &str) -> Option<()> {
        let unit = open_child_verified_dir(version, name, self.dev, self.euid)?;
        let retired = match unit.entry_stat(RETIRED) {
            Ok(st) if is_owned_dir(&st, self.dev, self.euid) => true,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            _ => return None,
        };
        if !retired
            && (stat_mtime(&unit.stat().ok()?)? >= self.cutoff
                || !unit
                    .entry_stat(GRAPH)
                    .is_ok_and(|st| is_owned_dir(&st, self.dev, self.euid)))
        {
            return None;
        }

        // Same Unix implementation as Kache's File::try_lock. Open an
        // existing inode and leave it in place for compilers and donors.
        let file = open_regular(&unit, c"unit.lock", self.dev, self.euid, libc::O_RDWR, 0)?;
        file.try_lock().ok()?;
        let _lock = UnitLock(file);
        if !retired && stat_mtime(&unit.stat().ok()?)? >= self.cutoff {
            return None;
        }
        let shape = self.inspect_unit(&unit, key, retired)?;
        let target = if retired { RETIRED } else { GRAPH };
        let target_name = target.to_owned();
        let dirs = verify_tree(
            &unit,
            std::iter::once(&target_name),
            self.dev,
            self.euid,
            &mut self.budget,
            None,
        )?;
        if self.budget.exhausted()
            || !recognized_graph(&dirs, self.cutoff, retired)
            || crate::process::received_signal().is_some()
        {
            return None;
        }
        self.deleted += 1;
        // Detach the entire graph before destroying any part of it. If a
        // process crashes, Kache sees either a whole graph or no graph at its
        // known path. A later pass can finish the detached tree.
        if !retired {
            if shape.seed {
                unit.unlink(SEED, false).ok()?;
            }
            rename_within(&unit, GRAPH, RETIRED).ok()?;
        }
        if self.budget.exhausted() || crate::process::received_signal().is_some() {
            return None;
        }
        sync_directory(&unit, self.budget.started + self.budget.max_elapsed)?;
        // Ownership and names were checked before the rename. Descendant
        // operations use those same directory descriptors after it.
        for dir in dirs.iter().rev() {
            if self.budget.exhausted() || crate::process::received_signal().is_some() {
                return None;
            }
            for file in &dir.files {
                if self.budget.exhausted() || crate::process::received_signal().is_some() {
                    return None;
                }
                dir.fd.unlink(&file.name, false).ok()?;
            }
            if let Some(parent) = dir.parent_idx {
                dirs[parent].fd.unlink(&dir.name, true).ok()?;
            }
        }
        if self.budget.exhausted() || crate::process::received_signal().is_some() {
            return None;
        }
        unit.unlink(RETIRED, true).ok()
    }

    fn inspect_unit(&mut self, unit: &SafeDir, key: &str, retired: bool) -> Option<Shape> {
        let mut shape = Shape::default();
        for entry in unit.names(9).ok()? {
            if !self.budget.take_entry() {
                return None;
            }
            let st = unit.entry_stat(&entry).ok()?;
            if !retired && stat_mtime(&st)? >= self.cutoff {
                return None;
            }
            match entry.to_bytes() {
                b"rustc" if is_owned_dir(&st, self.dev, self.euid) => shape.graph = true,
                b"rustc.oxide-retired" if retired && is_owned_dir(&st, self.dev, self.euid) => {}
                b"state.json" if retired && is_owned_regular(&st, self.dev, self.euid) => {}
                b"state.json" => {
                    let state: State = read_json(unit, &entry, self.dev, self.euid, 64 * 1024)?;
                    let used = UNIX_EPOCH.checked_add(Duration::from_secs(state.last_used_secs))?;
                    if !state.recognized(key) || used >= self.cutoff {
                        return None;
                    }
                }
                b"worktree-seed-v1"
                    if is_owned_regular(&st, self.dev, self.euid) && st.st_size == 64 =>
                {
                    shape.seed = true;
                }
                b"unit.lock" | b"in-flight.json" | b"bootstrap-env-dep"
                    if is_owned_regular(&st, self.dev, self.euid) => {}
                _ => return None,
            }
        }
        (shape.graph || retired).then_some(shape)
    }
}

#[derive(Default)]
struct Shape {
    graph: bool,
    seed: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct State {
    schema: u32,
    unit_key: String,
    phase: Phase,
    observation: Option<Observation>,
    active_leases: u8,
    last_used_secs: u64,
    in_flight: bool,
    cached_sources: Option<String>,
    last_sources: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Learning,
    Seed,
    Active,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Observation {
    cache_key: String,
    stable: String,
    sources_externs: String,
    #[serde(rename = "at_secs")]
    _at_secs: u64,
    primary_source: Option<String>,
}

impl State {
    fn recognized(&self, key: &str) -> bool {
        self.schema == 1
            && self.unit_key == key
            && !self.in_flight
            && matches!(self.phase, Phase::Learning | Phase::Active)
            && self.active_leases <= 8
            && self.observation.as_ref().is_some_and(|observation| {
                [
                    &observation.cache_key,
                    &observation.stable,
                    &observation.sources_externs,
                ]
                .into_iter()
                .all(|value| digest(value))
                    && observation.primary_source.as_deref().is_none_or(digest)
            })
            && self.cached_sources.as_deref().is_none_or(digest)
            && self.last_sources.as_deref().is_none_or(digest)
    }
}

fn digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn alphanumeric(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
}

fn crate_dir(name: &str) -> bool {
    name.rsplit_once('-').is_some_and(|(name, hash)| {
        !name.is_empty()
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
            && alphanumeric(hash)
    })
}

fn session_name(name: &str, lock: bool) -> bool {
    let mut fields = name.split('-');
    fields.next() == Some("s")
        && fields.next().is_some_and(alphanumeric)
        && fields.next().is_some_and(alphanumeric)
        && (lock
            || fields
                .next()
                .is_some_and(|key| key != "working" && alphanumeric(key)))
        && fields.next().is_none()
}

fn recognized_graph(dirs: &[super::VerifiedDir], cutoff: SystemTime, retired: bool) -> bool {
    (retired || dirs.len() >= 3)
        && dirs.iter().all(|dir| {
            (retired || dir.mtime < cutoff && dir.files.iter().all(|file| file.mtime < cutoff))
                && match dir.path.components().count() {
                    1 => dir.files.is_empty(),
                    2 => {
                        dir.name.to_str().is_ok_and(crate_dir)
                            && dir.files.iter().all(|file| {
                                file.name
                                    .to_str()
                                    .ok()
                                    .and_then(|name| name.strip_suffix(".lock"))
                                    .is_some_and(|name| session_name(name, true))
                            })
                    }
                    3 => {
                        dir.name
                            .to_str()
                            .is_ok_and(|name| session_name(name, false))
                            && dir.child_dirs.is_empty()
                            && (retired
                                || dir
                                    .files
                                    .iter()
                                    .any(|file| file.name.as_c_str() == c"dep-graph.bin"))
                            && dir.files.iter().all(|file| {
                                file.name.to_str().is_ok_and(|name| {
                                    matches!(
                                        name,
                                        "dep-graph.bin"
                                            | "metadata.rmeta"
                                            | "query-cache.bin"
                                            | "work-products.bin"
                                    ) || Path::new(name)
                                        .extension()
                                        .and_then(std::ffi::OsStr::to_str)
                                        .is_some_and(|ext| matches!(ext, "o" | "dwo" | "bc"))
                                })
                            })
                    }
                    _ => false,
                }
        })
}

struct UnitLock(File);

impl Drop for UnitLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

fn read_json<T: for<'de> Deserialize<'de>>(
    dir: &SafeDir,
    name: &CStr,
    dev: u64,
    euid: u32,
    max_bytes: u64,
) -> Option<T> {
    let file = open_regular(dir, name, dev, euid, libc::O_RDONLY, max_bytes)?;
    let mut bytes = Vec::new();
    file.take(max_bytes + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > max_bytes {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

#[allow(
    unsafe_code,
    reason = "Open a bounded regular file relative to a verified directory"
)]
fn open_regular(
    dir: &SafeDir,
    name: &CStr,
    dev: u64,
    euid: u32,
    flags: libc::c_int,
    max_bytes: u64,
) -> Option<File> {
    let before = dir.entry_stat(name).ok()?;
    if !is_owned_regular(&before, dev, euid) || u64::try_from(before.st_size).ok()? > max_bytes {
        return None;
    }
    // SAFETY: The directory descriptor and NUL-terminated name are live.
    let fd = unsafe {
        libc::openat(
            dir.0.as_raw_fd(),
            name.as_ptr(),
            flags | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
        )
    };
    if fd < 0 {
        return None;
    }
    // SAFETY: openat returned a newly owned descriptor.
    let file = unsafe { File::from_raw_fd(fd) };
    let meta = file.metadata().ok()?;
    let after = dir.entry_stat(name).ok()?;
    (meta.is_file()
        && meta.uid() == euid
        && meta.dev() == dev
        && meta.ino() == before.st_ino
        && after.st_ino == before.st_ino
        && after.st_dev == before.st_dev)
        .then_some(file)
}

#[allow(
    unsafe_code,
    reason = "Detach a verified graph relative to its locked unit"
)]
fn rename_within(dir: &SafeDir, from: &CStr, to: &CStr) -> std::io::Result<()> {
    let fd = dir.0.as_raw_fd();
    // SAFETY: Both names and the directory descriptor are live.
    if unsafe { libc::renameat(fd, from.as_ptr(), fd, to.as_ptr()) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

fn sync_directory(dir: &SafeDir, deadline: Instant) -> Option<()> {
    let directory = File::from(dir.0.try_clone().ok()?);
    let (sender, receiver) = std::sync::mpsc::channel();
    // A directory sync on macOS can wait for unrelated device writes. The
    // helper owns only a directory descriptor and cannot unlink anything.
    // On timeout the intact, detached graph stays for a later closeout.
    std::thread::Builder::new()
        .spawn(move || {
            let _ = sender.send(directory.sync_all());
        })
        .ok()?;
    receiver
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .ok()?
        .ok()
}

#[cfg(target_os = "macos")]
fn local_mount(mount: &libc::statfs) -> bool {
    mount.f_flags & (libc::MNT_LOCAL | libc::MNT_IGNORE_OWNERSHIP) as u32 == libc::MNT_LOCAL as u32
}

#[cfg(target_os = "linux")]
fn local_mount(mount: &libc::statfs) -> bool {
    matches!(
        mount.f_type,
        libc::EXT4_SUPER_MAGIC
            | libc::BTRFS_SUPER_MAGIC
            | libc::XFS_SUPER_MAGIC
            | libc::TMPFS_MAGIC
            | libc::OVERLAYFS_SUPER_MAGIC
            | libc::F2FS_SUPER_MAGIC
    )
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn local_mount(_mount: &libc::statfs) -> bool {
    false
}

fn read_cursor(root: &SafeDir, dev: u64, euid: u32) -> Option<Position> {
    let position: Position = read_json(root, c".oxide-kache-prune-cursor", dev, euid, 512)?;
    (digest(&position.unit) || position.unit == "~").then_some(position)
}

fn write_cursor(build_dir: &Path, root: &SafeDir, position: &Position, dev: u64, euid: u32) {
    let name = c".oxide-kache-prune-cursor";
    match root.entry_stat(name) {
        Ok(st) if is_owned_regular(&st, dev, euid) && read_cursor(root, dev, euid).is_some() => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        _ => return,
    }
    let Ok(bytes) = serde_json::to_vec(position) else {
        return;
    };
    let Ok(mut temp) = tempfile::Builder::new()
        .prefix(".oxide-kache-cursor-")
        .tempfile_in(build_dir)
    else {
        return;
    };
    if temp.write_all(&bytes).is_ok() {
        let _ = temp.persist(build_dir.join(CURSOR));
    }
}

#[cfg(test)]
mod tests;
