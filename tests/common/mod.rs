use std::path::{Path, PathBuf};

#[path = "../../src/test_fixture.rs"]
#[allow(dead_code)]
mod test_fixture;
#[allow(unused_imports)]
#[allow(dead_code)]
pub(crate) use test_fixture::internal_test_root;
pub(crate) use test_fixture::TempDir;

/// Find a companion binary at run time so its slot-specific path is not part
/// of the integration test crate's compile-time environment.
#[allow(dead_code)]
pub(crate) fn bin_exe(name: &str) -> PathBuf {
    let nextest_variable = format!("NEXTEST_BIN_EXE_{name}");
    if let Some(path) = std::env::var_os(&nextest_variable) {
        return PathBuf::from(path);
    }

    let cargo_variable = format!("CARGO_BIN_EXE_{name}");
    if let Some(path) = std::env::var_os(&cargo_variable) {
        return PathBuf::from(path);
    }

    let test_executable = std::env::current_exe().unwrap_or_else(|error| {
        panic!("could not resolve the current test executable while locating `{name}`: {error}")
    });
    let binary = test_executable
        .parent()
        .and_then(Path::parent)
        .map(|profile_directory| {
            profile_directory.join(format!("{name}{}", std::env::consts::EXE_SUFFIX))
        });

    match binary {
        Some(path) if path.is_file() => path,
        Some(path) => panic!(
            "could not find binary `{name}`: neither `{nextest_variable}` nor `{cargo_variable}` is set; tried `{}` from test executable `{}`",
            path.display(),
            test_executable.display()
        ),
        None => panic!(
            "could not find binary `{name}`: neither `{nextest_variable}` nor `{cargo_variable}` is set; could not derive a profile directory from test executable `{}`",
            test_executable.display()
        ),
    }
}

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
