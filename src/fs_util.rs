//! Small no-follow directory reads and diagnostic names used by pool validation.
//! Storage ownership and deletion belong to Barge.

use std::ffi::{CStr, CString, OsStr};
use std::fs;
use std::io;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, IntoRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;

pub fn is_finder_metadata(name: &OsStr) -> bool {
    let name = name.as_bytes();
    name == b".DS_Store" || (name.len() > 2 && name.starts_with(b"._"))
}

/// Whether a no-follow `metadata` is a Finder metadata file the tree may hold:
/// a regular caller-owned file on `device`.
pub fn is_tolerated_metadata_file(metadata: &fs::Metadata, device: u64) -> bool {
    metadata.file_type().is_file() && metadata.dev() == device && metadata.uid() == caller_uid()
}

#[allow(unsafe_code, reason = "Calls libc getuid")]
fn caller_uid() -> u32 {
    // SAFETY: getuid has no preconditions and cannot fail.
    unsafe { libc::getuid() }
}

/// An entry name safe to print: printable ASCII except `"` and `\` as is,
/// every other byte (control, non-ASCII, non-UTF-8) as `\xNN`, at most
/// 64 input bytes followed by `...` when longer.
pub(crate) fn entry_label(name: &OsStr) -> String {
    use std::fmt::Write as _;
    let bytes = name.as_bytes();
    let mut label = String::new();
    for &byte in bytes.iter().take(64) {
        if byte == b' ' || (byte.is_ascii_graphic() && byte != b'"' && byte != b'\\') {
            label.push(char::from(byte));
        } else {
            let _ = write!(label, "\\x{byte:02x}");
        }
    }
    if bytes.len() > 64 {
        label.push_str("...");
    }
    label
}

/// Open `name` in `parent` as a directory, never through a link. Used by the
/// callers' own recursion so every level stays descriptor-relative.
#[allow(unsafe_code, reason = "Calls libc openat")]
pub fn open_directory_at(parent: BorrowedFd<'_>, name: &CStr) -> io::Result<OwnedFd> {
    // SAFETY: `parent` and the C string are live for the call.
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is a newly owned descriptor.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Read names from an owned directory descriptor. The stream closes it on drop.
/// The caller chooses whether its offset is shared or independent.
#[allow(
    unsafe_code,
    reason = "Reads a POSIX directory stream and its thread-local errno"
)]
pub fn directory_names(fd: OwnedFd, limit: usize) -> io::Result<Vec<CString>> {
    struct Stream(*mut libc::DIR);
    impl Drop for Stream {
        #[allow(unsafe_code, reason = "Calls libc closedir")]
        fn drop(&mut self) {
            // SAFETY: this guard owns the live stream.
            unsafe { libc::closedir(self.0) };
        }
    }

    let fd = fd.into_raw_fd();
    // SAFETY: fd is an owned open directory descriptor.
    let raw = unsafe { libc::fdopendir(fd) };
    if raw.is_null() {
        let error = io::Error::last_os_error();
        // SAFETY: fdopendir failed and did not take ownership.
        unsafe { libc::close(fd) };
        return Err(error);
    }
    let stream = Stream(raw);
    let mut names = Vec::new();
    loop {
        #[cfg(target_os = "macos")]
        // SAFETY: this is the current thread's errno cell.
        let errno = unsafe { libc::__error() };
        #[cfg(not(target_os = "macos"))]
        // SAFETY: this is the current thread's errno cell.
        let errno = unsafe { libc::__errno_location() };
        // SAFETY: errno belongs to this thread; stream is live.
        unsafe { *errno = 0 };
        let entry = unsafe { libc::readdir(stream.0) };
        if entry.is_null() {
            // SAFETY: errno belongs to this thread.
            let error = unsafe { *errno };
            return if error == 0 {
                Ok(names)
            } else {
                Err(io::Error::from_raw_os_error(error))
            };
        }
        // SAFETY: readdir returns a live entry with a NUL-terminated name.
        let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
        if name.to_bytes() != b"." && name.to_bytes() != b".." {
            names.push(name.to_owned());
            if names.len() >= limit {
                return Ok(names);
            }
        }
    }
}
