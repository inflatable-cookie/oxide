use std::path::{Path, PathBuf};

#[path = "../../src/test_fixture.rs"]
#[allow(dead_code)]
mod test_fixture;
pub(crate) use test_fixture::TempDir;

#[allow(dead_code)]
pub struct Scratch(pub PathBuf, TempDir);

#[allow(dead_code)]
impl Scratch {
    pub fn new(prefix: &str) -> Self {
        let (variable, base) = match std::env::var_os("OXIDE_TEST_INTERNAL_ROOT") {
            Some(base) => ("OXIDE_TEST_INTERNAL_ROOT", PathBuf::from(base)),
            None => (
                "TMPDIR",
                PathBuf::from(
                    std::env::var_os("TMPDIR")
                        .unwrap_or_else(|| panic!("TMPDIR must name a test fixture directory")),
                ),
            ),
        };
        let temp = TempDir::with_base(variable, &base, prefix)
            .unwrap_or_else(|error| panic!("{variable} fixture creation failed: {error}"));
        Self(temp.path().to_path_buf(), temp)
    }

    #[allow(dead_code)]
    pub fn path(&self) -> &Path {
        &self.0
    }
}
