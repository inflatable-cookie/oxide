//! Test-only temporary directory helpers that keep fixtures out of the checkout.

use std::fs::{self, DirBuilder};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

/// Return the validated task temporary directory from `TMPDIR`.
pub(crate) fn temp_dir() -> PathBuf {
    let base = std::env::var_os("TMPDIR")
        .unwrap_or_else(|| panic!("TMPDIR must name an absolute existing directory"));
    checked_base("TMPDIR", Path::new(&base)).unwrap_or_else(|message| panic!("{message}"))
}

/// Return the validated task scratch directory, falling back to validated `TMPDIR`.
pub(crate) fn task_scratch_dir() -> PathBuf {
    match std::env::var_os("OXIDE_TASK_SCRATCH_ROOT") {
        Some(base) => checked_base("OXIDE_TASK_SCRATCH_ROOT", Path::new(&base))
            .unwrap_or_else(|message| panic!("{message}")),
        None => temp_dir(),
    }
}

/// Return the validated internal fixture root, falling back to validated `TMPDIR`.
#[allow(dead_code)]
pub(crate) fn internal_test_root() -> PathBuf {
    match std::env::var_os("OXIDE_TEST_INTERNAL_ROOT") {
        Some(base) => checked_base("OXIDE_TEST_INTERNAL_ROOT", Path::new(&base))
            .unwrap_or_else(|message| panic!("{message}")),
        None => temp_dir(),
    }
}

/// A private temporary directory that removes itself when dropped.
#[derive(Debug)]
pub(crate) struct TempDir {
    path: PathBuf,
}

impl TempDir {
    /// Create a fresh directory under the validated task `TMPDIR`.
    pub(crate) fn new(label: &str) -> io::Result<Self> {
        Self::with_base("TMPDIR", &temp_dir(), label)
    }

    /// Create a fresh directory under a caller-selected test root.
    pub(crate) fn with_base(variable: &str, base: &Path, label: &str) -> io::Result<Self> {
        let base = checked_base(variable, base).unwrap_or_else(|message| panic!("{message}"));
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos());

        for _ in 0..100 {
            let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            let path = base.join(format!(
                "oxide-{label}-{}-{timestamp}-{id}",
                std::process::id()
            ));
            let mut builder = DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            match builder.create(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }

        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "could not allocate a unique test fixture directory",
        ))
    }

    /// The fixture directory itself.
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

pub(crate) fn checked_base(variable: &str, base: &Path) -> Result<PathBuf, String> {
    let invalid = |reason: &str| {
        format!("{variable} must name an absolute existing directory outside the repository checkout: {reason}")
    };

    if base.as_os_str().is_empty() {
        return Err(invalid("the value is empty"));
    }
    if !base.is_absolute() {
        return Err(invalid("the path is relative"));
    }

    let canonical = fs::canonicalize(base)
        .map_err(|error| invalid(&format!("the path cannot be resolved: {error}")))?;
    if !canonical.is_dir() {
        return Err(invalid("the path is not a directory"));
    }

    let checkout = fs::canonicalize(env!("CARGO_MANIFEST_DIR"))
        .expect("the Cargo manifest directory must exist while tests run");
    if canonical.starts_with(checkout) {
        return Err(invalid("the path is inside the repository checkout"));
    }

    Ok(canonical)
}
