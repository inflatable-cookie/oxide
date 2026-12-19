//! File syncs, directory syncs and renames of Oxide's own control files, each
//! under a fixed name (oxide#538).
//!
//! On macOS a sync asks the whole device to flush, so one can take minutes
//! behind another process's writes. Control writes therefore sync with the
//! admission and pool locks released wherever they can. Every call here is
//! timed: when one does run under the admission lock, the long-hold record
//! names the operation and the file. Names are fixed text, never a path.

use crate::timing;
use std::fs::{self, File};
use std::io;
use std::path::Path;
use std::time::Instant;

/// A disk operation a lock holder can be waiting on.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Operation {
    FileSync,
    DirectorySync,
    Rename,
}

impl Operation {
    const fn name(self) -> &'static str {
        match self {
            Self::FileSync => "file sync",
            Self::DirectorySync => "directory sync",
            Self::Rename => "rename",
        }
    }
}

/// Sync `file`'s bytes. `name` is what a long hold calls the file.
pub fn file(file: &File, name: &'static str) -> io::Result<()> {
    observed(Operation::FileSync, name, || file.sync_all())
}

/// Sync `directory`, so the renames and removals in it survive a crash.
pub fn directory(directory: &File, name: &'static str) -> io::Result<()> {
    observed(Operation::DirectorySync, name, || directory.sync_all())
}

/// Rename `from` over `to`. It is not durable until the directory is synced.
pub fn rename(from: &Path, to: &Path, name: &'static str) -> io::Result<()> {
    observed(Operation::Rename, name, || fs::rename(from, to))
}

/// The fixed name of a control file. Record and slot numbers are left out, and
/// an unrecognised file is only called a control file.
#[must_use]
pub fn file_name(path: &Path) -> &'static str {
    match directory_of(path) {
        "origins" => return "slot origin",
        "bindings" => return "checkout binding",
        _ => {}
    }
    match leaf(path) {
        "state.json" => "state.json",
        "ledger.json" => "ledger.json",
        "config.json" => "config.json",
        "idle-evictions.json" => "idle-evictions.json",
        "held-eviction.json" => "held-eviction.json",
        _ => "control file",
    }
}

/// The fixed name of a directory Oxide keeps control files in.
#[must_use]
pub fn directory_name(path: &Path) -> &'static str {
    match leaf(path) {
        "oxide-managed" => "control directory",
        "origins" => "slot origins directory",
        _ => "pool directory",
    }
}

fn leaf(path: &Path) -> &str {
    path.file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
}

fn directory_of(path: &Path) -> &str {
    path.parent().map_or("", leaf)
}

fn observed(
    operation: Operation,
    name: &'static str,
    action: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    let started = Instant::now();
    #[cfg(debug_assertions)]
    let result = injection::run(operation, name).and_then(|()| action());
    #[cfg(not(debug_assertions))]
    let result = action();
    timing::held_operation(operation.name(), name, started.elapsed());
    result
}

/// Debug builds only: a test stands in for a slow or failing disk. The hook
/// runs on the calling thread just before the real operation.
#[cfg(debug_assertions)]
#[doc(hidden)]
pub mod injection {
    use super::{io, Operation};
    use std::cell::RefCell;
    use std::rc::Rc;

    type Hook = Rc<dyn Fn(Operation, &'static str) -> io::Result<()>>;

    thread_local! {
        static HOOK: RefCell<Option<Hook>> = const { RefCell::new(None) };
    }

    pub(super) fn run(operation: Operation, name: &'static str) -> io::Result<()> {
        // Cloned out, so a hook may itself reach a control write.
        let hook = HOOK.with_borrow(Clone::clone);
        hook.map_or(Ok(()), |hook| hook(operation, name))
    }

    /// Run `body` with `hook` in front of every named operation this thread
    /// makes. An error from the hook replaces the operation.
    pub fn with_hook<T>(
        hook: impl Fn(Operation, &'static str) -> io::Result<()> + 'static,
        body: impl FnOnce() -> T,
    ) -> T {
        struct Restore(Option<Hook>);
        impl Drop for Restore {
            fn drop(&mut self) {
                HOOK.set(self.0.take());
            }
        }
        let _restore = Restore(HOOK.replace(Some(Rc::new(hook))));
        body()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_never_carry_a_path_or_a_record_number() {
        let named = |path: &str| file_name(Path::new(path));
        assert_eq!(named("/p/secret/oxide-managed/state.json"), "state.json");
        assert_eq!(named("/p/secret/ledger.json"), "ledger.json");
        assert_eq!(named("/p/oxide-managed/origins/41.json"), "slot origin");
        assert_eq!(named("/p/secret/secret.json"), "control file");
        assert_eq!(directory_name(Path::new("/p/secret")), "pool directory");
    }
}
