//! Recognition of Cargo layout-v2 compile units for generation retention.

use super::{
    is_owned_dir, is_owned_regular, open_child_verified_dir, stat_atime, stat_mtime, verify_tree,
    SafeDir, UnitInspect, WalkBudget,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::ffi::{CStr, CString};
use std::fs::{File, FileTimes};
use std::io::Read as _;
use std::os::unix::fs::MetadataExt as _;

const MAX_FINGERPRINT_BYTES: u64 = 64 * 1024;
const MAX_OUTPUT_ENTRIES: usize = 512;

/// Fields that survive a checkout-path or dependency-fingerprint change but
/// distinguish target, compile kind, features and code generation settings.
#[derive(Deserialize, Serialize)]
struct Fingerprint {
    rustc: u64,
    target: u64,
    profile: u64,
    features: String,
    declared_features: String,
    rustflags: Vec<String>,
    config: u64,
    compile_kind: u64,
}

pub(super) fn identity(
    unit: &UnitInspect,
    hash: &str,
    dev: u64,
    euid: u32,
    budget: &mut WalkBudget,
) -> Option<String> {
    if unit.subdirs.iter().any(|name| name.as_c_str() == c"run") {
        return None;
    }
    let [(fingerprint, _)] = unit.arm_targets.as_slice() else {
        return None;
    };
    let name = fingerprint.to_str().ok()?;
    let (target, executable) = compile_target(name)?;
    let out = open_child_verified_dir(&unit.meta_fd, c"out", dev, euid)?;
    if !recognized_outputs(&out, &target, hash, executable, dev, euid, budget) {
        return None;
    }

    let json = CString::new(format!("{name}.json")).ok()?;
    let fields = read_fingerprint(&unit.fp_fd, &json, dev, euid)?;
    let mut digest = Sha256::new();
    digest.update(name.as_bytes());
    digest.update([0]);
    digest.update(serde_json::to_vec(&fields).ok()?);
    Some(oxide_storage::lower_hex(&digest.finalize()))
}

fn compile_target(name: &str) -> Option<(String, bool)> {
    for prefix in [
        "test-integration-test-",
        "test-example-",
        "test-bench-",
        "test-bin-",
        "test-lib-",
        "build-script-",
        "bin-",
        "example-",
    ] {
        if let Some(target) = name
            .strip_prefix(prefix)
            .filter(|target| !target.is_empty())
        {
            return Some((target.replace('-', "_"), true));
        }
    }
    name.strip_prefix("lib-")
        .filter(|target| !target.is_empty())
        .map(|target| (target.replace('-', "_"), false))
}

fn recognized_outputs(
    out: &SafeDir,
    target: &str,
    hash: &str,
    executable: bool,
    dev: u64,
    euid: u32,
    budget: &mut WalkBudget,
) -> bool {
    let Some(entries) = out.names(MAX_OUTPUT_ENTRIES + 1).ok() else {
        return false;
    };
    if entries.is_empty() || entries.len() > MAX_OUTPUT_ENTRIES {
        return false;
    }
    let mut files = Vec::new();
    let mut bundle = None;
    for entry in &entries {
        if !budget.take_entry() {
            return false;
        }
        let Ok(name) = entry.to_str() else {
            return false;
        };
        let Ok(st) = out.entry_stat(entry) else {
            return false;
        };
        if is_owned_regular(&st, dev, euid) {
            files.push((name, st.st_mode & 0o111 != 0));
        } else if executable && is_owned_dir(&st, dev, euid) && bundle.is_none() {
            bundle = Some((entry, name));
        } else {
            return false;
        }
    }
    let hashed = format!("{target}-{hash}");
    if executable {
        let mut executables = files.iter().filter(|(_, is_executable)| *is_executable);
        if let Some(&(name, _)) = executables.next() {
            return (name == target || name == hashed)
                && executables.next().is_none()
                && bundle.is_none_or(|(entry, bundle)| {
                    bundle.strip_suffix(".dSYM") == Some(name)
                        && verify_tree(out, std::iter::once(entry), dev, euid, budget, None)
                            .is_some()
                })
                && files.iter().all(|&(file, is_executable)| {
                    is_executable || is_compile_companion(file, name)
                });
        }
        // Cargo check also writes bin/test fingerprints. Its output is
        // metadata only, with a profile distinct from a codegen unit.
        let metadata = format!("lib{hashed}.rmeta");
        return bundle.is_none()
            && files.iter().any(|&(name, _)| name == metadata)
            && files
                .iter()
                .all(|&(name, _)| name == metadata || is_compile_companion(name, &hashed));
    }
    let mut artifact_found = false;
    files.into_iter().all(|(file, _)| {
        if file
            .strip_prefix("lib")
            .and_then(|file| file.strip_prefix(&hashed))
            .is_some_and(|ext| matches!(ext, ".rmeta" | ".rlib" | ".so" | ".dylib" | ".a"))
        {
            artifact_found = true;
            return true;
        }
        is_compile_companion(file, &hashed)
    }) && artifact_found
}

fn is_compile_companion(file: &str, stem: &str) -> bool {
    file.strip_prefix(stem).is_some_and(|suffix| {
        suffix == ".d"
            || suffix
                .strip_prefix('.')
                .and_then(|suffix| suffix.strip_suffix(".rcgu.o"))
                .is_some_and(|object| !object.is_empty())
    })
}

#[allow(
    unsafe_code,
    reason = "Open a bounded fingerprint relative to its verified directory"
)]
fn read_fingerprint(dir: &SafeDir, name: &CStr, dev: u64, euid: u32) -> Option<Fingerprint> {
    use std::os::fd::{AsRawFd as _, FromRawFd as _};

    let before = dir.entry_stat(name).ok()?;
    if !is_owned_regular(&before, dev, euid)
        || u64::try_from(before.st_size).ok()? > MAX_FINGERPRINT_BYTES
    {
        return None;
    }
    let atime = stat_atime(&before)?;
    let mtime = stat_mtime(&before)?;
    // SAFETY: The directory descriptor and NUL-terminated name are live.
    let fd = unsafe {
        libc::openat(
            dir.0.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
        )
    };
    if fd < 0 {
        return None;
    }
    // SAFETY: openat returned a newly owned descriptor.
    let file = unsafe { File::from_raw_fd(fd) };
    let meta = file.metadata().ok()?;
    if meta.ino() != before.st_ino
        || meta.dev() != oxide_storage::volume::metadata_device_number(before.st_dev)
    {
        return None;
    }
    let mut bytes = Vec::new();
    let read = (&file)
        .take(MAX_FINGERPRINT_BYTES + 1)
        .read_to_end(&mut bytes);
    let after = file.metadata().ok()?;
    if after.modified().ok()? != mtime {
        return None;
    }
    // Parsing the JSON is Oxide activity. Preserve the access time Cargo left,
    // including on a parse failure, so it never looks like a Cargo read.
    if after.accessed().ok()? != atime {
        file.set_times(FileTimes::new().set_accessed(atime)).ok()?;
    }
    let len = u64::try_from(read.ok()?).ok()?;
    if len > MAX_FINGERPRINT_BYTES {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}
