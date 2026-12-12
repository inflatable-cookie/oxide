//! A converted run's executable and optional temp, independent of its build slot.

use crate::{child_temp, config, process, store, summary};
use std::fs::{self, DirBuilder, File, OpenOptions, Permissions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};
use tempfile::TempDir;

const PREFIX: &str = "run-v1-";
const NONCE_LEN: usize = 16;
const GROUP_FILE: &str = "group";
// Bound both enumeration and the logical size of a clone or fallback copy.
const MAX_ENTRIES: usize = 4096;
const MAX_FILES: usize = 256;
const MAX_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const MAX_PREPARATION: Duration = Duration::from_secs(10);

pub(super) struct Snapshot {
    directory: TempDir,
    lock: File,
    original: PathBuf,
    executable: PathBuf,
    temp: Option<PathBuf>,
}

impl Snapshot {
    pub(super) fn prepare(original: PathBuf, owned_temp: bool) -> Result<Self, String> {
        let root = config::Facts::from_env().state_dir()?.join("runs");
        Self::create(&root, original, owned_temp).map_err(|error| {
            format!(
                "could not prepare the run snapshot in {}: {error}",
                root.display()
            )
        })
    }

    fn create(root: &Path, original: PathBuf, owned_temp: bool) -> io::Result<Self> {
        let name = original.file_name().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "run executable has no file name",
            )
        })?;
        DirBuilder::new().recursive(true).mode(0o700).create(root)?;
        sweep(root)?;
        // Serialize only creation and the sweeper's claim. Once locked, each
        // run directory is independent and no tree walk holds the root lock.
        let root_lock = lock_root(root)?;
        let directory = tempfile::Builder::new()
            .prefix(PREFIX)
            .rand_bytes(NONCE_LEN)
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in(root)?;
        let lock = private_directory(directory.path())?;
        lock.lock()?;
        drop(root_lock);

        let bin = directory.path().join("bin");
        let executable = bin.join(name);
        let snapshot = Self {
            temp: owned_temp.then(|| directory.path().join("tmp")),
            directory,
            lock,
            original,
            executable,
        };
        fs::create_dir(&bin)?;
        snapshot_files(&snapshot.original, &bin)?;
        if let Some(temp) = &snapshot.temp {
            DirBuilder::new().mode(0o700).create(temp)?;
        }
        Ok(snapshot)
    }

    pub(super) fn original(&self) -> &Path {
        &self.original
    }

    pub(super) fn command(&self) -> Command {
        let mut command = Command::new(&self.executable);
        command.arg0(&self.original);
        command
    }

    pub(super) fn apply_temp(&self, command: &mut Command) {
        if let Some(temp) = &self.temp {
            for name in child_temp::VARIABLES {
                command.env(name, temp);
            }
        }
    }

    pub(super) fn run(self, mut command: Command) -> Result<u8, String> {
        record_group(&mut command, &self.directory.path().join(GROUP_FILE))
            .map_err(|error| format!("could not prepare run group tracking: {error}"))?;
        let (mut group, foreground) = process::start_foreground_group(&mut command)
            .map_err(|error| format!("could not execute {}: {error}", self.executable.display()))?;
        let status = match process::wait_leader(&mut group) {
            Ok(status) => status,
            Err(error) => {
                // The record outlives a failed wait. The next sweep waits for
                // group absence before deleting either the image or temp.
                let _ = self.directory.keep();
                return Err(error);
            }
        };
        process::wait_group_empty(group.id);
        drop(foreground);
        // The exit status stays the program's even if cleanup has to retry.
        let path = self.directory.path().to_path_buf();
        if let Err(error) = self.directory.close() {
            warn_cleanup(&path, &error);
        }
        drop(self.lock);
        Ok(process::exit_code(status))
    }
}

fn private_directory(path: &Path) -> io::Result<File> {
    store::open_control_directory(path)
        .map_err(io::Error::other)?
        .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
}

fn lock_root(root: &Path) -> io::Result<File> {
    let directory = private_directory(root)?;
    directory.lock()?;
    Ok(directory)
}

fn sweep(root: &Path) -> io::Result<()> {
    // Check ownership before even enumerating names under the root.
    private_directory(root)?;
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        if !entry
            .file_name()
            .to_str()
            .and_then(|name| name.strip_prefix(PREFIX))
            .is_some_and(|nonce| {
                nonce.len() == NONCE_LEN && nonce.bytes().all(|b| b.is_ascii_alphanumeric())
            })
        {
            continue;
        }
        let path = entry.path();
        let root_lock = lock_root(root)?;
        let Ok(lock) = private_directory(&path) else {
            continue;
        };
        let claimed = store::flock_nonblocking(&lock).map_err(io::Error::other)?;
        drop(root_lock);
        if claimed && group_absent(&path.join(GROUP_FILE)) {
            if let Err(error) = fs::remove_dir_all(&path) {
                warn_cleanup(&path, &error);
            }
        }
    }
    Ok(())
}

fn warn_cleanup(path: &Path, error: &io::Error) {
    summary::eprint_warning(&format!(
        "warning: could not remove run state {}: {error}",
        path.display()
    ));
}

fn group_absent(path: &Path) -> bool {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) if file.metadata().is_ok_and(|meta| meta.is_file()) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return true,
        _ => return false,
    };
    let mut bytes = Vec::new();
    if file.take(5).read_to_end(&mut bytes).is_err() {
        return false;
    }
    match bytes.as_slice() {
        [] => true,
        &[a, b, c, d] => process::group_empty(i32::from_ne_bytes([a, b, c, d])),
        _ => false,
    }
}

#[allow(unsafe_code, reason = "Records the child's process group before exec")]
fn record_group(command: &mut Command, path: &Path) -> io::Result<()> {
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    // The child becomes the group leader before this hook. Between fork and
    // exec it still holds the inherited directory lock. Even if Oxide dies,
    // the sweep cannot see an unlocked directory until the child has recorded
    // its group or failed to start. Both descriptors close on exec.
    // SAFETY: getpid and write are async-signal-safe; the captured File owns
    // the descriptor and bytes is initialized for the length passed to write.
    unsafe {
        command.pre_exec(move || {
            let bytes = libc::getpid().to_ne_bytes();
            let written = libc::write(file.as_raw_fd(), bytes.as_ptr().cast(), bytes.len());
            if written == 4 {
                Ok(())
            } else if written < 0 {
                Err(io::Error::last_os_error())
            } else {
                Err(io::Error::from(io::ErrorKind::WriteZero))
            }
        });
    }
    Ok(())
}

fn snapshot_files(original: &Path, destination: &Path) -> io::Result<()> {
    let parent = original
        .parent()
        .ok_or_else(|| io::Error::other("run executable has no parent"))?;
    let name = original
        .file_name()
        .ok_or_else(|| io::Error::other("run executable has no name"))?;
    let deadline = Instant::now() + MAX_PREPARATION;
    let mut files = 0;
    let mut bytes = 0_u64;
    let mut found = false;
    for (index, entry) in fs::read_dir(parent)?.enumerate() {
        if index >= MAX_ENTRIES || Instant::now() >= deadline {
            return Err(io::Error::other("run snapshot enumeration limit exceeded"));
        }
        let entry = entry?;
        let entry_name = entry.file_name();
        let metadata = fs::metadata(entry.path())?;
        let main = entry_name == name;
        let library = Path::new(&entry_name)
            .extension()
            .is_some_and(|ext| matches!(ext.to_str(), Some("dylib" | "dll" | "so")))
            || entry_name
                .to_str()
                .is_some_and(|name| name.contains(".so."));
        if !main && !(metadata.is_file() && (metadata.mode() & 0o111 != 0 || library)) {
            continue;
        }
        if !metadata.is_file() || (main && metadata.mode() & 0o111 == 0) {
            return Err(io::Error::other("Cargo target is not an executable file"));
        }
        files += 1;
        bytes = bytes
            .checked_add(metadata.len())
            .ok_or_else(|| io::Error::other("run snapshot size overflow"))?;
        if files > MAX_FILES || bytes > MAX_BYTES {
            return Err(io::Error::other("run snapshot file or size limit exceeded"));
        }
        copy_file(
            &entry.path(),
            &destination.join(&entry_name),
            &metadata,
            deadline,
        )?;
        found |= main;
    }
    if !found {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "run executable disappeared",
        ));
    }
    Ok(())
}

fn copy_file(
    original: &Path,
    destination: &Path,
    expected: &fs::Metadata,
    deadline: Instant,
) -> io::Result<()> {
    let mut source = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(original)?;
    let before = source.metadata()?;
    if !before.is_file()
        || before.dev() != expected.dev()
        || before.ino() != expected.ino()
        || before.len() != expected.len()
        || before.modified()? != expected.modified()?
    {
        return Err(io::Error::other("run snapshot source changed"));
    }
    let mode = before.mode() & 0o555;
    #[cfg(target_os = "macos")]
    let cloned = clone_file(&source, destination)?;
    #[cfg(not(target_os = "macos"))]
    let cloned = false;
    if !cloned {
        let mut output = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(destination)?;
        #[cfg(target_os = "linux")]
        let cloned = reflink(&source, &output);
        #[cfg(not(target_os = "linux"))]
        let cloned = false;
        if !cloned {
            output.set_len(0)?;
            let mut remaining = before.len();
            let mut buffer = vec![0; 64 * 1024];
            while remaining > 0 {
                if Instant::now() >= deadline {
                    return Err(io::Error::other("run snapshot time limit exceeded"));
                }
                let amount = usize::try_from(remaining.min(buffer.len() as u64)).unwrap();
                let read = match source.read(&mut buffer[..amount]) {
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    result => result?,
                };
                if read == 0 {
                    return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
                }
                output.write_all(&buffer[..read])?;
                remaining -= read as u64;
            }
        }
    }
    let after = source.metadata()?;
    if before.len() != after.len()
        || before.modified()? != after.modified()?
        || Instant::now() >= deadline
    {
        return Err(io::Error::other(
            "run snapshot source changed or time limit exceeded",
        ));
    }
    fs::set_permissions(destination, Permissions::from_mode(mode))?;
    Ok(())
}

#[cfg(target_os = "macos")]
#[allow(
    unsafe_code,
    reason = "Calls fclonefileat for an APFS copy-on-write clone"
)]
fn clone_file(source: &File, destination: &Path) -> io::Result<bool> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let destination = CString::new(destination.as_os_str().as_bytes())?;
    // SAFETY: source owns the live descriptor and destination is a C string.
    Ok(
        unsafe { libc::fclonefileat(source.as_raw_fd(), libc::AT_FDCWD, destination.as_ptr(), 0) }
            == 0,
    )
}

#[cfg(target_os = "linux")]
#[allow(unsafe_code, reason = "Calls the Linux FICLONE ioctl")]
fn reflink(source: &File, destination: &File) -> bool {
    // SAFETY: both descriptors are live files and FICLONE takes the source fd by value.
    unsafe { libc::ioctl(destination.as_raw_fd(), libc::FICLONE, source.as_raw_fd()) == 0 }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Stdio;

    #[test]
    fn snapshot_many_executable_siblings() {
        let fixture = crate::test_fixture::TempDir::new("run-snapshot-many").unwrap();
        let source = fixture.path().join("target/debug");
        fs::create_dir_all(&source).unwrap();
        let program = source.join("bin-000");
        // A small compiled program makes the fixture representative of a
        // workspace with many top-level binaries without copying test harnesses.
        let code = fixture.path().join("main.rs");
        fs::write(&code, "fn main() {}\n").unwrap();
        assert!(Command::new("rustc")
            .arg(&code)
            .arg("-o")
            .arg(&program)
            .status()
            .unwrap()
            .success());
        for number in 1..100 {
            fs::hard_link(&program, source.join(format!("bin-{number:03}"))).unwrap();
        }
        let bytes = fs::metadata(&program).unwrap().len() * 100;
        let start = Instant::now();
        let snapshot = Snapshot::create(&fixture.path().join("runs"), program, false).unwrap();
        eprintln!("100 binaries, {bytes} logical bytes: {:?}", start.elapsed());
        assert_eq!(
            fs::read_dir(snapshot.executable.parent().unwrap())
                .unwrap()
                .count(),
            100
        );
    }

    #[test]
    fn snapshot_rejects_oversized_sibling_without_leaving_run_state() {
        let fixture = crate::test_fixture::TempDir::new("run-snapshot-limit").unwrap();
        let source = fixture.path().join("source");
        fs::create_dir(&source).unwrap();
        let program = source.join("program");
        fs::write(&program, b"program").unwrap();
        fs::set_permissions(&program, Permissions::from_mode(0o700)).unwrap();
        let sibling = source.join("large");
        File::create(&sibling)
            .unwrap()
            .set_len(MAX_BYTES + 1)
            .unwrap();
        fs::set_permissions(&sibling, Permissions::from_mode(0o700)).unwrap();
        let root = fixture.path().join("runs");
        assert!(Snapshot::create(&root, program, false).is_err());
        assert_eq!(fs::read_dir(root).unwrap().count(), 0);
    }

    #[test]
    fn sweep_keeps_an_orphaned_live_group_then_removes_its_image_and_temp() {
        let fixture = crate::test_fixture::TempDir::new("run-sweep").unwrap();
        let root = fixture.path().join("runs");
        let program = fixture.path().join("program");
        fs::write(&program, b"#!/bin/sh\nread -r line\n").unwrap();
        fs::set_permissions(&program, Permissions::from_mode(0o700)).unwrap();

        let abandoned = Snapshot::create(&root, program.clone(), true).unwrap();
        let path = abandoned.directory.keep();
        drop(abandoned.lock);
        let snapshot = Snapshot::create(&root, program, true).unwrap();
        assert!(!path.exists(), "pre-launch crash state was kept");

        let temp = snapshot.temp.as_ref().unwrap();
        fs::write(temp.join("program.tmp"), b"data").unwrap();
        let mut command = snapshot.command();
        command.stdin(Stdio::piped());
        snapshot.apply_temp(&mut command);
        for name in child_temp::VARIABLES {
            assert!(command
                .get_envs()
                .any(|(key, value)| key == name && value == Some(temp.as_os_str())));
        }
        record_group(&mut command, &snapshot.directory.path().join(GROUP_FILE)).unwrap();
        let mut group = process::OwnedGroup::spawn(&mut command);
        let path = snapshot.directory.keep();
        drop(snapshot.lock);
        sweep(&root).unwrap();
        assert!(snapshot.executable.is_file());
        assert!(temp.join("program.tmp").is_file());

        drop(group.child.stdin.take());
        process::wait_leader(&mut group).unwrap();
        process::wait_group_empty(group.id);
        sweep(&root).unwrap();
        assert!(
            !path.exists(),
            "orphaned run state was kept after group closure"
        );
    }
}
