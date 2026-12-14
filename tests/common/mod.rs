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
    let cargo_variable = format!("CARGO_BIN_EXE_{name}");
    bin_exe_with(
        name,
        std::env::var_os(&nextest_variable),
        std::env::var_os(&cargo_variable),
        std::env::current_exe,
    )
}

fn bin_exe_with<F>(
    name: &str,
    nextest: Option<std::ffi::OsString>,
    cargo: Option<std::ffi::OsString>,
    current_executable: F,
) -> PathBuf
where
    F: FnOnce() -> std::io::Result<PathBuf>,
{
    let nextest_variable = format!("NEXTEST_BIN_EXE_{name}");
    if let Some(path) = nextest {
        return checked_env_binary(name, &nextest_variable, path);
    }

    let cargo_variable = format!("CARGO_BIN_EXE_{name}");
    if let Some(path) = cargo {
        return checked_env_binary(name, &cargo_variable, path);
    }

    let test_executable = current_executable().unwrap_or_else(|error| {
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

fn checked_env_binary(name: &str, variable: &str, path: std::ffi::OsString) -> PathBuf {
    let path = PathBuf::from(path);
    if path.is_file() {
        path
    } else {
        panic!(
            "could not find binary `{name}`: `{variable}` points to missing path `{}`",
            path.display()
        )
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

#[cfg(test)]
mod bin_exe_tests {
    use super::{bin_exe_with, TempDir};
    use std::fs;
    use std::path::{Path, PathBuf};

    fn test_executable(root: &Path) -> PathBuf {
        let path = root.join("debug/deps/test-binary");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "test").unwrap();
        path
    }

    fn binary(root: &Path, name: &str) -> PathBuf {
        let path = root.join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "binary").unwrap();
        path
    }

    #[test]
    fn nextest_binary_takes_precedence_over_cargo() {
        let scratch = TempDir::new("bin-exe").unwrap();
        let nextest = binary(scratch.path(), "nextest-oxide");
        let cargo = binary(scratch.path(), "cargo-oxide");
        let found = bin_exe_with(
            "oxide",
            Some(nextest.clone().into_os_string()),
            Some(cargo.into_os_string()),
            || panic!("current_exe must not be called when Nextest supplies the binary"),
        );
        assert_eq!(found, nextest);
    }

    #[test]
    fn cargo_binary_is_used_when_nextest_did_not_set_one() {
        let scratch = TempDir::new("bin-exe").unwrap();
        let cargo = binary(scratch.path(), "cargo-oxide");
        let found = bin_exe_with("oxide", None, Some(cargo.clone().into_os_string()), || {
            panic!("current_exe must not be called when Cargo supplies the binary")
        });
        assert_eq!(found, cargo);
    }

    #[test]
    fn profile_directory_fallback_finds_the_companion_binary() {
        let scratch = TempDir::new("bin-exe").unwrap();
        let test_executable = test_executable(scratch.path());
        let expected = binary(&scratch.path().join("debug"), "oxide");
        let found = bin_exe_with("oxide", None, None, || Ok(test_executable.clone()));
        assert_eq!(found, expected);
    }

    #[test]
    fn missing_environment_binary_panics_with_its_variable_and_path() {
        let scratch = TempDir::new("bin-exe").unwrap();
        let path = scratch.path().join("missing-oxide");
        let panic = std::panic::catch_unwind(|| {
            bin_exe_with("oxide", Some(path.clone().into_os_string()), None, || {
                panic!("current_exe must not be called when Nextest supplies the binary")
            })
        })
        .unwrap_err();
        let message = panic.downcast_ref::<String>().unwrap();
        assert!(message.contains("NEXTEST_BIN_EXE_oxide"), "{message}");
        assert!(message.contains(&path.display().to_string()), "{message}");
    }

    #[test]
    fn missing_fallback_binary_panics_with_the_path_it_tried() {
        let scratch = TempDir::new("bin-exe").unwrap();
        let test_executable = test_executable(scratch.path());
        let path = scratch
            .path()
            .join("debug")
            .join(format!("oxide{}", std::env::consts::EXE_SUFFIX));
        let panic = std::panic::catch_unwind(|| {
            bin_exe_with("oxide", None, None, || Ok(test_executable.clone()))
        })
        .unwrap_err();
        let message = panic.downcast_ref::<String>().unwrap();
        assert!(message.contains(&path.display().to_string()), "{message}");
    }
}
