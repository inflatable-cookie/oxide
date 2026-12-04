use std::ffi::{CStr, CString, OsStr};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

pub struct Scratch(pub PathBuf);

impl Scratch {
    #[allow(unsafe_code, reason = "Calls libc mkdtemp")]
    pub fn new(prefix: &str) -> Self {
        let base = std::env::var_os("OXIDE_TEST_INTERNAL_ROOT")
            .map_or_else(std::env::temp_dir, PathBuf::from);
        let template = base.join(format!("{prefix}.XXXXXX"));
        let mut name = CString::new(template.as_os_str().as_bytes())
            .unwrap()
            .into_bytes_with_nul();
        // SAFETY: the buffer is writable, NUL-terminated, and ends in XXXXXX.
        assert!(!unsafe { libc::mkdtemp(name.as_mut_ptr().cast()) }.is_null());
        let name = CStr::from_bytes_until_nul(&name).unwrap();
        Self(std::fs::canonicalize(PathBuf::from(OsStr::from_bytes(name.to_bytes()))).unwrap())
    }

    #[allow(dead_code)]
    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
