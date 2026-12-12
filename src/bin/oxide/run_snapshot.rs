//! A converted run's executable and optional temp, independent of its build slot.

use crate::{child_temp, config, process, store, summary};
use std::fs::{self, DirBuilder, File, OpenOptions, Permissions};
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::TempDir;

const PREFIX: &str = "run-v1-";
const NONCE_LEN: usize = 16;
const GROUP_FILE: &str = "group";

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
        copy_executable(&snapshot.original, &snapshot.executable)?;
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

fn copy_executable(original: &Path, destination: &Path) -> io::Result<()> {
    let mut source = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(original)?;
    let before = source.metadata()?;
    let mode = before.mode() & 0o555;
    if !before.is_file() || mode & 0o111 == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Cargo target is not an executable file",
        ));
    }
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
        if !reflink(&source, &output) {
            output.set_len(0)?;
            io::copy(&mut source, &mut output)?;
        }
        #[cfg(not(target_os = "linux"))]
        io::copy(&mut source, &mut output)?;
    }
    let after = source.metadata()?;
    if before.len() != after.len() || before.modified()? != after.modified()? {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Cargo target changed during snapshot",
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
