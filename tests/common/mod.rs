use std::path::{Path, PathBuf};

#[path = "../../src/test_fixture.rs"]
#[allow(dead_code)]
mod test_fixture;
#[allow(unused_imports)]
#[allow(dead_code)]
pub(crate) use test_fixture::internal_test_root;
pub(crate) use test_fixture::TempDir;

#[allow(dead_code)]
pub struct Scratch(pub PathBuf, TempDir);

#[allow(dead_code)]
impl Scratch {
    pub fn new(prefix: &str) -> Self {
        let base = test_fixture::internal_test_root();
        let temp =
            TempDir::with_base("OXIDE_TEST_INTERNAL_ROOT", &base, prefix).unwrap_or_else(|error| {
                panic!("OXIDE_TEST_INTERNAL_ROOT fixture creation failed: {error}")
            });
        Self(temp.path().to_path_buf(), temp)
    }

    #[allow(dead_code)]
    pub fn path(&self) -> &Path {
        &self.0
    }
}
