//! Watch the existing permit markers before counting on their exemptions.
//! The admission gate only asks whether the queue has any event. Registration
//! and descriptor cleanup run outside the gate.

use std::fs::File;
use std::io;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::Path;

use super::control_io::{flock_shared_nonblocking, read_private_file};

#[derive(Default)]
pub(super) struct PermitWatch(Option<Notifications>);

impl PermitWatch {
    pub(super) fn held(&mut self, path: &Path) -> Result<bool, String> {
        let Some(file) = read_private_file(path)? else {
            return Ok(false);
        };
        if Self::probe(&file)? {
            return Ok(false);
        }
        let result = self.watch_and_check(file);
        result.map_err(|error| format!("cannot watch Oxide permit {}: {error}", path.display()))
    }

    fn probe(file: &File) -> Result<bool, String> {
        oxide_storage::lease::admission_cost::front::count(|sample| sample.control_probes += 1);
        flock_shared_nonblocking(file)
    }

    fn watch_and_check(&mut self, file: File) -> io::Result<bool> {
        if self.0.is_none() {
            self.0 = Some(Notifications::new()?);
        }
        let notifications = self.0.as_mut().expect("notification queue was opened");

        // Watch this exact inode before probing again. A closure between
        // the first probe and registration can only be trusted if the
        // second probe still finds a holder.
        notifications.watch(&file)?;
        if Self::probe(&file).map_err(io::Error::other)? {
            return Ok(false);
        }
        notifications.keep(file);
        Ok(true)
    }

    pub(super) fn still_current(&self) -> Result<bool, String> {
        let Some(notifications) = &self.0 else {
            return Ok(true);
        };
        oxide_storage::lease::admission_cost::front::count(|sample| sample.permit_checks += 1);
        notifications
            .unchanged()
            .map_err(|error| format!("cannot recheck Oxide permit notifications: {error}"))
    }
}

#[cfg(target_os = "macos")]
struct Notifications {
    queue: OwnedFd,
    markers: Vec<File>,
}

#[cfg(target_os = "macos")]
impl Notifications {
    #[allow(unsafe_code, reason = "Calls libc kqueue")]
    fn new() -> io::Result<Self> {
        // SAFETY: kqueue takes no arguments. On success it returns a new fd
        // and the kernel closes it across exec.
        let fd = unsafe { libc::kqueue() };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: fd is newly owned.
        let queue = unsafe { OwnedFd::from_raw_fd(fd) };
        Ok(Self {
            queue,
            markers: Vec::new(),
        })
    }

    #[allow(unsafe_code, reason = "Calls libc kevent")]
    fn watch(&self, file: &File) -> io::Result<()> {
        let interest = libc::kevent {
            ident: libc::uintptr_t::try_from(file.as_raw_fd()).map_err(io::Error::other)?,
            filter: libc::EVFILT_VNODE,
            flags: libc::EV_ADD,
            fflags: libc::NOTE_FUNLOCK
                | libc::NOTE_ATTRIB
                | libc::NOTE_DELETE
                | libc::NOTE_RENAME
                | libc::NOTE_REVOKE,
            data: 0,
            udata: std::ptr::null_mut(),
        };
        // SAFETY: interest contains one valid change. No output is requested.
        let result = unsafe {
            libc::kevent(
                self.queue.as_raw_fd(),
                &raw const interest,
                1,
                std::ptr::null_mut(),
                0,
                std::ptr::null(),
            )
        };
        check_syscall(result).map(|_| ())
    }

    fn keep(&mut self, file: File) {
        // kqueue removes the registration when this descriptor closes.
        self.markers.push(file);
    }

    #[allow(unsafe_code, reason = "Calls libc kevent")]
    fn unchanged(&self) -> io::Result<bool> {
        let mut event = std::mem::MaybeUninit::<libc::kevent>::uninit();
        let timeout = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: there are no changes and event has space for one entry.
        retry_interrupted(|| unsafe {
            libc::kevent(
                self.queue.as_raw_fd(),
                std::ptr::null(),
                0,
                event.as_mut_ptr(),
                1,
                &raw const timeout,
            )
        })
        .map(|count| count == 0)
    }
}

#[cfg(target_os = "linux")]
struct Notifications(OwnedFd);

#[cfg(target_os = "linux")]
impl Notifications {
    #[allow(unsafe_code, reason = "Calls libc inotify_init1")]
    fn new() -> io::Result<Self> {
        // SAFETY: inotify_init1 creates a new queue with the requested flags.
        let fd =
            check_syscall(unsafe { libc::inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK) })?;
        // SAFETY: fd is newly owned.
        Ok(Self(unsafe { OwnedFd::from_raw_fd(fd) }))
    }

    #[allow(unsafe_code, reason = "Calls libc inotify_add_watch")]
    fn watch(&self, file: &File) -> io::Result<()> {
        // Procfs resolves the already validated descriptor, pinning the watch
        // to the inode even if the original path is replaced during setup.
        let path = std::ffi::CString::new(format!("/proc/self/fd/{}", file.as_raw_fd()))
            .map_err(io::Error::other)?;
        let events =
            libc::IN_CLOSE_WRITE | libc::IN_ATTRIB | libc::IN_MOVE_SELF | libc::IN_DELETE_SELF;
        // SAFETY: path is NUL-terminated and both descriptors are open.
        let result = unsafe { libc::inotify_add_watch(self.0.as_raw_fd(), path.as_ptr(), events) };
        check_syscall(result).map(|_| ())
    }

    #[allow(
        clippy::unused_self,
        reason = "Only the macOS event queue needs to retain a watched descriptor"
    )]
    fn keep(&mut self, _file: File) {}

    #[allow(unsafe_code, reason = "Calls libc poll")]
    fn unchanged(&self) -> io::Result<bool> {
        let mut queue = libc::pollfd {
            fd: self.0.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: queue has one initialized entry and the timeout is zero.
        retry_interrupted(|| unsafe { libc::poll(&raw mut queue, 1, 0) }).map(|count| count == 0)
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
struct Notifications;

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
impl Notifications {
    fn new() -> io::Result<Self> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "permit notifications are unavailable",
        ))
    }

    fn watch(&self, _file: &File) -> io::Result<()> {
        unreachable!("creating the notification queue must succeed first")
    }

    #[allow(
        clippy::unused_self,
        reason = "Only the macOS event queue needs to retain a watched descriptor"
    )]
    fn keep(&mut self, _file: File) {}

    fn unchanged(&self) -> io::Result<bool> {
        unreachable!("creating the notification queue must succeed first")
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn check_syscall(result: libc::c_int) -> io::Result<libc::c_int> {
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(result)
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn retry_interrupted(mut call: impl FnMut() -> libc::c_int) -> io::Result<libc::c_int> {
    loop {
        match check_syscall(call()) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            result => return result,
        }
    }
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod tests {
    use super::*;
    use crate::store::control_io::{probe_lock, Probe};
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    #[test]
    #[allow(unsafe_code, reason = "Calls libc fcntl")]
    fn an_exited_marker_owner_invalidates_the_permit_watch() {
        let base = std::env::var_os("OXIDE_TASK_SCRATCH_ROOT")
            .map_or_else(std::env::temp_dir, std::path::PathBuf::from);
        let dir = base.join(format!("oxide-permit-owner-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("marker");
        let Probe::Free(marker) = probe_lock(&path, true).unwrap() else {
            panic!("a fresh marker is free");
        };
        let fd = marker.as_raw_fd();
        let mut command = Command::new("/bin/cat");
        command.stdin(Stdio::piped());
        // SAFETY: the child changes the one inherited descriptor using
        // fcntl before exec. The parent keeps it open until spawn returns.
        unsafe {
            command.pre_exec(move || check_syscall(libc::fcntl(fd, libc::F_SETFD, 0)).map(|_| ()));
        }
        let mut child = command.spawn().unwrap();
        drop(marker);
        let mut watch = PermitWatch::default();
        let held = watch.held(&path);
        let unchanged = watch.still_current();
        child.kill().unwrap();
        child.wait().unwrap();

        assert!(held.unwrap());
        assert!(unchanged.unwrap());
        assert!(!watch.still_current().unwrap());
        assert!(!PermitWatch::default().held(&path).unwrap());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
