//! Restore caller temp for test binaries when Cargo has no configured runner.

use crate::{cargo_home, child_temp, cli, wrapper};
use std::ffi::{OsStr, OsString};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;

const RUNNER_ARG: &str = "__oxide_test_temp_runner";
const SAVED: [&str; 3] = [
    "OXIDE_TEST_TEMP_TMPDIR",
    "OXIDE_TEST_TEMP_TMP",
    "OXIDE_TEST_TEMP_TEMP",
];

/// The runner is this executable, so Cargo and nextest preserve argv and cwd.
pub(crate) fn hidden() -> Option<u8> {
    let mut args = std::env::args_os();
    args.next();
    if args.next().as_deref() != Some(OsStr::new(RUNNER_ARG)) {
        return None;
    }
    let Some(program) = args.next() else {
        eprintln!("oxide: test runner has no program");
        return Some(101);
    };
    let mut command = Command::new(program);
    command.args(args);
    for (name, saved) in child_temp::VARIABLES.into_iter().zip(SAVED) {
        if let Some(value) = std::env::var_os(saved) {
            if let Some(path) = usable(&value) {
                command.env(name, path);
            } else {
                eprintln!("oxide: test keeps slot {name}: caller directory is no longer usable");
            }
        }
        command.env_remove(saved);
    }
    let error = command.exec();
    eprintln!("oxide: cannot execute test: {error}");
    Some(101)
}

fn usable(value: &OsStr) -> Option<std::path::PathBuf> {
    if value.is_empty() {
        return None;
    }
    let path = std::fs::canonicalize(value).ok()?;
    (std::fs::metadata(&path).ok()?.is_dir() && searchable_and_writable(&path)).then_some(path)
}

#[allow(unsafe_code, reason = "Calls libc faccessat")]
fn searchable_and_writable(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: path is a NUL-terminated string and faccessat only checks access.
    unsafe {
        libc::faccessat(
            libc::AT_FDCWD,
            path.as_ptr(),
            libc::W_OK | libc::X_OK,
            libc::AT_EACCESS,
        ) == 0
    }
}

fn has_runner(document: &serde_json::Value) -> bool {
    document.get("include").is_some()
        || document.pointer("/build/target").is_some()
        || document
            .get("target")
            .and_then(|v| v.as_object())
            .is_some_and(|targets| {
                targets
                    .values()
                    .any(|target| target.get("runner").is_some())
            })
}

fn runner_env(name: &OsStr) -> bool {
    let name = name.to_string_lossy();
    (name.starts_with("CARGO_TARGET_") && name.ends_with("_RUNNER")) || name == "CARGO_BUILD_RUNNER"
}

fn configured(args: &[OsString]) -> bool {
    if std::env::vars_os().any(|(name, _)| runner_env(&name)) {
        return true;
    }
    let Ok(configs) = wrapper::config_values(args) else {
        return true;
    };
    if configs_configured(&configs) {
        return true;
    }
    let Ok(cwd) = std::env::current_dir() else {
        return true;
    };
    let Ok(home) = cargo_home::resolve() else {
        return true;
    };
    let Ok(files) = wrapper::config_files(&cwd, &home) else {
        return true;
    };
    files_configured(&files)
}

fn configs_configured(configs: &[String]) -> bool {
    configs.iter().any(|config| {
        toml::from_str::<serde_json::Value>(config).map_or(true, |doc| has_runner(&doc))
    })
}

fn files_configured(files: &[std::path::PathBuf]) -> bool {
    files
        .iter()
        .any(|file| cargo_home::read_config(file).map_or(true, |doc| has_runner(&doc)))
}

/// Outcome of configuring the test-only temp runner.
#[derive(Debug, Eq, PartialEq)]
pub(crate) struct Outcome {
    /// Detail for `OXIDE_VERBOSE=1` `temp:` summary output.
    pub(crate) note: String,
    /// Actionable fallback warning kept visible in default summary output.
    pub(crate) warning: Option<String>,
}

impl Outcome {
    fn inherited(temp: &Path, unusable_alias: bool) -> Self {
        let shown = wrapper::shown(&temp.to_string_lossy());
        if unusable_alias {
            let reason = "unusable caller temp values keep slot temp";
            Self {
                note: format!("tests inherit {shown}; {reason}"),
                warning: Some(reason.to_owned()),
            }
        } else {
            Self {
                note: format!("tests inherit {shown}"),
                warning: None,
            }
        }
    }

    fn kept_slot_routine(reason: &str) -> Self {
        Self {
            note: format!("tests keep slot temp: {reason}"),
            warning: None,
        }
    }

    fn kept_slot_warning(reason: &str) -> Self {
        let text = format!("tests keep slot temp: {reason}");
        Self {
            warning: Some(text.clone()),
            note: text,
        }
    }
}

/// Configure the test-only runner, or explain why the slot temp is retained.
pub(crate) fn apply(
    invocation: &cli::Invocation,
    chosen: &child_temp::Chosen,
    command: &mut Command,
) -> Option<Outcome> {
    if invocation.test_args().is_none() || !matches!(chosen, child_temp::Chosen::Oxide(_)) {
        return None;
    }
    let values = child_temp::VARIABLES.map(std::env::var_os);
    let args = if invocation.command == "exec" {
        &invocation.tool[..]
    } else {
        &invocation.cargo_args[..]
    };
    apply_with(invocation, chosen, command, values, configured(args))
}

fn apply_with(
    invocation: &cli::Invocation,
    chosen: &child_temp::Chosen,
    command: &mut Command,
    values: [Option<OsString>; 3],
    runner_configured: bool,
) -> Option<Outcome> {
    if invocation.test_args().is_none() || !matches!(chosen, child_temp::Chosen::Oxide(_)) {
        return None;
    }
    let Some(value) = values[0].as_deref() else {
        return Some(Outcome::kept_slot_routine("caller TMPDIR is unset"));
    };
    let Some(temp) = usable(value) else {
        return Some(Outcome::kept_slot_warning("caller TMPDIR is unusable"));
    };
    let args = if invocation.command == "exec" {
        &invocation.tool[..]
    } else {
        &invocation.cargo_args[..]
    };
    if runner_configured {
        return Some(Outcome::kept_slot_warning(
            "a Cargo runner is configured or cannot be ruled out",
        ));
    }
    // Cargo resolves the host when --target is absent. Refuse ambiguous target
    // configurations rather than silently injecting a runner for the wrong one.
    let mut rustc = Command::new(std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()));
    rustc.arg("-vV");
    let Ok(output) = cargo_home::bounded_stdout(rustc, std::time::Duration::from_secs(10), 4096)
    else {
        return Some(Outcome::kept_slot_warning("cannot determine the Rust host"));
    };
    let text = String::from_utf8_lossy(&output);
    let Some(host) = text.lines().find_map(|line| line.strip_prefix("host: ")) else {
        return Some(Outcome::kept_slot_warning("cannot determine the Rust host"));
    };
    #[cfg(test)]
    let exe = std::env::var_os("OXIDE_TEST_TEMP_RUNNER_EXE")
        .map(std::path::PathBuf::from)
        .map_or_else(std::env::current_exe, Ok);
    #[cfg(not(test))]
    let exe = std::env::current_exe();
    let Ok(exe) = exe else {
        return Some(Outcome::kept_slot_warning("cannot find Oxide runner"));
    };
    let Some(exe) = exe.to_str().filter(|v| !v.chars().any(char::is_whitespace)) else {
        return Some(Outcome::kept_slot_warning(
            "Oxide runner path contains whitespace or is not UTF-8",
        ));
    };
    let mut targets = invocation.targets.clone();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--" {
            break;
        }
        if arg == "--target" {
            let Some(target) = iter.next().and_then(|v| v.to_str()) else {
                return Some(Outcome::kept_slot_warning("unknown Cargo target"));
            };
            targets.push(target.to_owned());
        } else if let Some(target) = arg.to_str().and_then(|v| v.strip_prefix("--target=")) {
            targets.push(target.to_owned());
        }
    }
    if let Some(target) = std::env::var_os("CARGO_BUILD_TARGET") {
        let Some(target) = target.to_str() else {
            return Some(Outcome::kept_slot_warning("unknown Cargo target"));
        };
        targets.push(target.to_owned());
    }
    targets.push(host.to_owned());
    for target in &targets {
        if !target
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Some(Outcome::kept_slot_warning("unsupported Cargo target"));
        }
    }
    for target in targets {
        command.env(
            format!(
                "CARGO_TARGET_{}_RUNNER",
                target.replace('-', "_").to_ascii_uppercase()
            ),
            format!("{exe} {RUNNER_ARG}"),
        );
    }
    let mut unusable_alias = false;
    for (saved, value) in SAVED.into_iter().zip(values) {
        if let Some(path) = value.as_deref().and_then(usable) {
            command.env(saved, path);
        } else {
            unusable_alias |= value.is_some();
            command.env_remove(saved);
        }
    }
    Some(Outcome::inherited(&temp, unusable_alias))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runner_detection_is_conservative() {
        for text in [
            "[target.aarch64-apple-darwin]\nrunner = 'custom'",
            "[target.'cfg(unix)']\nrunner = ['custom', '--flag']",
            "include = ['other.toml']",
            "[build]\ntarget = 'other-target'",
        ] {
            let document = toml::from_str(text).unwrap();
            assert!(has_runner(&document), "{text}");
        }
        let document = toml::from_str("[target.x86_64-unknown-linux-gnu]\nrustflags = []").unwrap();
        assert!(!has_runner(&document));
    }

    #[test]
    fn config_arguments_and_layers_fail_closed() {
        let args = vec![
            OsString::from("--config"),
            OsString::from("target.x86_64.runner='my-runner'"),
        ];
        assert!(configs_configured(&wrapper::config_values(&args).unwrap()));
        assert!(configs_configured(&["not valid toml [".into()]));
        let fixture = crate::cargo_layout::support::Fixture::new("runner-config");
        let path = fixture.0.join("config.toml");
        std::fs::write(&path, "[target.'cfg(unix)']\nrunner = 'custom'").unwrap();
        assert!(files_configured(std::slice::from_ref(&path)));
        std::fs::write(&path, "[build]\njobs = 1").unwrap();
        assert!(!files_configured(std::slice::from_ref(&path)));
        std::fs::write(&path, "[broken").unwrap();
        assert!(files_configured(std::slice::from_ref(&path)));
        std::fs::remove_file(&path).unwrap();
        assert!(files_configured(&[path]));
    }

    #[test]
    fn runner_environment_names_are_detected() {
        assert!(runner_env(OsStr::new(
            "CARGO_TARGET_AARCH64_APPLE_DARWIN_RUNNER"
        )));
        assert!(runner_env(OsStr::new("CARGO_BUILD_RUNNER")));
        assert!(!runner_env(OsStr::new("CARGO_TARGET_DIR")));
    }

    #[test]
    fn test_invocations_are_recognized() {
        let args = |values: &[&str]| values.iter().map(OsString::from).collect::<Vec<_>>();
        for (command, options) in [
            ("test", vec![]),
            ("nextest", vec!["run"]),
            ("exec", vec!["--", "cargo", "test"]),
            ("exec", vec!["--", "cargo", "nextest", "run"]),
        ] {
            let invocation = if command == "exec" {
                cli::parse_exec(&args(&options)).unwrap().unwrap()
            } else {
                cli::parse_leased(command, &args(&options)).unwrap()
            };
            assert!(invocation.test_args().is_some(), "{command} {options:?}");
            assert!(invocation.uses_slot_test_target(), "{command} {options:?}");
        }
        assert!(cli::parse_leased("nextest", &args(&["list"]))
            .unwrap()
            .test_args()
            .is_none());
        for (command, options) in [
            ("test", vec!["--no-run"]),
            ("nextest", vec!["run", "--no-run"]),
            ("exec", vec!["--output", "debug", "--", "cargo", "test"]),
            (
                "exec",
                vec!["--", "cargo", "test", "--target-dir=elsewhere"],
            ),
        ] {
            let invocation = if command == "exec" {
                cli::parse_exec(&args(&options)).unwrap().unwrap()
            } else {
                cli::parse_leased(command, &args(&options)).unwrap()
            };
            assert!(invocation.test_args().is_some(), "{command} {options:?}");
            assert!(!invocation.uses_slot_test_target(), "{command} {options:?}");
        }
    }

    #[test]
    fn only_commands_without_checkout_test_units_share_a_slot_with_tests() {
        let args = |values: &[&str]| values.iter().map(OsString::from).collect::<Vec<_>>();
        let shares = |command: &str, options: &[&str]| {
            cli::parse_leased(command, &args(options))
                .unwrap()
                .shares_test_slot()
        };
        for (command, options) in [
            ("test", vec![]),
            ("nextest", vec!["run"]),
            ("build", vec![]),
            ("build", vec!["--workspace", "--release", "--", "--tests"]),
            ("run", vec!["--bin", "app", "--", "--all-targets"]),
            ("check", vec!["--all-targets"]),
            ("clippy", vec!["--workspace", "--tests"]),
        ] {
            assert!(shares(command, &options), "{command} {options:?}");
        }
        for (command, options) in [
            ("build", vec!["--tests"]),
            ("build", vec!["--test", "spawn"]),
            ("build", vec!["--test=spawn"]),
            ("build", vec!["--benches"]),
            ("build", vec!["--bench=speed"]),
            ("build", vec!["--all-targets"]),
            ("test", vec!["--no-run"]),
            ("bench", vec![]),
            ("doc", vec![]),
            ("custom-tool", vec![]),
        ] {
            assert!(!shares(command, &options), "{command} {options:?}");
        }
        let exec = cli::parse_exec(&args(&["--", "cargo", "build", "--all-targets"]))
            .unwrap()
            .unwrap();
        assert!(!exec.shares_test_slot());
    }

    #[test]
    fn owned_temp_configures_a_runner_for_a_test() {
        use crate::cargo_layout::support::Fixture;
        let fixture = Fixture::new("test-temp");
        let pool = fixture.0.join("pool");
        let slot = pool.join("slot");
        std::fs::create_dir_all(&slot).unwrap();
        let identity = child_temp::Identity {
            store_id: "store".into(),
            slot_id: "slot".into(),
            incarnation: "1".into(),
            lease_id: "lease".into(),
        };
        let chosen = child_temp::choose_with(None, &pool, &slot, &identity, usize::MAX).unwrap();
        let invocation = cli::parse_leased("test", &[]).unwrap();
        let mut command = Command::new("cargo");
        let values = [Some(fixture.0.clone().into_os_string()), None, None];
        let outcome = apply_with(&invocation, &chosen, &mut command, values, false).unwrap();
        assert!(outcome.note.starts_with("tests inherit "), "{outcome:?}");
        assert_eq!(outcome.warning, None);
        assert!(command.get_envs().any(|(name, value)| runner_env(name)
            && value.is_some_and(|v| v.to_string_lossy().contains(RUNNER_ARG))));

        // Actionable fallback reasons surface as default warnings.
        let mut blocked_command = Command::new("cargo");
        let blocked = apply_with(
            &invocation,
            &chosen,
            &mut blocked_command,
            [Some(fixture.0.clone().into_os_string()), None, None],
            true,
        )
        .unwrap();
        assert_eq!(
            blocked.warning.as_deref(),
            Some("tests keep slot temp: a Cargo runner is configured or cannot be ruled out")
        );

        let mut unusable_command = Command::new("cargo");
        let unusable = apply_with(
            &invocation,
            &chosen,
            &mut unusable_command,
            [
                Some(OsString::from("/nonexistent-oxide-tmpdir")),
                None,
                None,
            ],
            false,
        )
        .unwrap();
        assert_eq!(
            unusable.warning.as_deref(),
            Some("tests keep slot temp: caller TMPDIR is unusable")
        );
    }

    fn test_profile_dir(exe: &Path) -> Option<&Path> {
        if exe
            .parent()
            .is_some_and(|parent| parent.file_name() == Some(OsStr::new("deps")))
        {
            return exe.parent().and_then(Path::parent);
        }
        // Cargo 1.100 layout v2 places test binaries under `<root>/<rel>/build/<pkg>/<hash>/out/<bin>`.
        exe.parent()
            .filter(|dir| dir.file_name() == Some(OsStr::new("out")))
            .and_then(Path::parent)
            .and_then(Path::parent)
            .and_then(Path::parent)
            .filter(|dir| dir.file_name() == Some(OsStr::new("build")))
            .and_then(Path::parent)
    }

    fn barge_slot_build_rel(profile_dir: &Path) -> Option<(&Path, &Path)> {
        for depth in [1usize, 2] {
            let mut root = profile_dir;
            for _ in 0..depth {
                root = root.parent()?;
            }
            let Some(slot) = root.parent() else {
                continue;
            };
            let is_barge_slot = slot.join(oxide_storage::storage::ROOT_MARKER).is_file();
            let has_target_markers =
                root.join("CACHEDIR.TAG").is_file() || profile_dir.join(".cargo-lock").is_file();
            if is_barge_slot && !has_target_markers {
                let rel = profile_dir.strip_prefix(root).ok()?;
                return Some((slot, rel));
            }
        }
        None
    }

    fn resolve_runner_exe(
        exe: &Path,
        cargo_build_build_dir: Option<&OsStr>,
        cargo_target_dir: Option<&OsStr>,
    ) -> Result<std::path::PathBuf, String> {
        let Some(profile_dir) = test_profile_dir(exe) else {
            return Err(format!(
                "cannot resolve built oxide binary from test executable {}",
                exe.display()
            ));
        };
        let runner_exe = if let Some(build_dir) = cargo_build_build_dir
            .map(Path::new)
            .filter(|bd| profile_dir.starts_with(bd))
        {
            let rel = profile_dir.strip_prefix(build_dir).map_err(|_| {
                format!(
                    "cannot derive profile path from {} beneath {}",
                    profile_dir.display(),
                    build_dir.display()
                )
            })?;
            if rel.as_os_str().is_empty() {
                return Err(format!(
                    "test executable {} has no profile subdirectory beneath {}",
                    exe.display(),
                    build_dir.display()
                ));
            }
            if let Some(target_dir) = cargo_target_dir {
                if profile_dir.starts_with(target_dir) {
                    profile_dir.join("oxide")
                } else {
                    Path::new(target_dir).join(rel).join("oxide")
                }
            } else if let Some(slot) = build_dir
                .parent()
                .filter(|slot| slot.join(oxide_storage::storage::ROOT_MARKER).is_file())
            {
                slot.join("test-target").join(rel).join("oxide")
            } else {
                return Err(format!(
                    "missing CARGO_TARGET_DIR for separated build directory {}",
                    build_dir.display()
                ));
            }
        } else if let Some((slot, rel)) = barge_slot_build_rel(profile_dir) {
            cargo_target_dir
                .map_or_else(|| slot.join("test-target"), std::path::PathBuf::from)
                .join(rel)
                .join("oxide")
        } else {
            profile_dir.join("oxide")
        };

        if runner_exe.is_file() {
            Ok(runner_exe)
        } else {
            Err(format!(
                "missing built oxide binary for {}: expected {}",
                exe.display(),
                runner_exe.display()
            ))
        }
    }

    #[test]
    fn resolve_runner_exe_uses_current_target_without_stale_fallback() {
        use crate::cargo_layout::support::Fixture;

        let fixture = Fixture::new("runner-exe-resolution");
        let root = &fixture.0;

        // Stale checkout binary must never mask a missing current-run binary.
        let stale_checkout = root.join("checkout/target/debug/oxide");
        std::fs::create_dir_all(stale_checkout.parent().unwrap()).unwrap();
        std::fs::write(&stale_checkout, b"stale").unwrap();

        // 1. Monolithic checkout target layouts (both v1 `deps/` and v2 `build/.../out/`).
        let std_target_bin = root.join("checkout/target/debug/oxide");
        let std_deps_exe = root.join("checkout/target/debug/deps/oxide-1234");
        let std_v2_exe = root.join("checkout/target/debug/build/oxide-storage/abcd/out/oxide-abcd");
        assert_eq!(
            resolve_runner_exe(&std_deps_exe, None, None).unwrap(),
            std_target_bin
        );
        assert_eq!(
            resolve_runner_exe(&std_v2_exe, None, None).unwrap(),
            std_target_bin
        );

        // 2. Monolithic target literally named `build` (`cargo test --target-dir build`)
        //    with CARGO_TARGET_DIR unset must resolve `<checkout>/build/debug/oxide`
        //    and reject missing binaries rather than looking in `test-target/`.
        let mistaken_test_target = root.join("checkout/test-target/debug/oxide");
        std::fs::create_dir_all(mistaken_test_target.parent().unwrap()).unwrap();
        std::fs::write(&mistaken_test_target, b"unrelated").unwrap();
        let build_target_exe =
            root.join("checkout/build/debug/build/oxide-storage/abcd/out/oxide-abcd");
        let err = resolve_runner_exe(&build_target_exe, None, None).unwrap_err();
        assert!(
            err.contains("checkout/build/debug/oxide"),
            "expected missing build-named target error, got: {err}"
        );
        let build_target_bin = root.join("checkout/build/debug/oxide");
        std::fs::create_dir_all(build_target_bin.parent().unwrap()).unwrap();
        std::fs::write(&build_target_bin, b"monolithic-build").unwrap();
        assert_eq!(
            resolve_runner_exe(&build_target_exe, None, None).unwrap(),
            build_target_bin
        );

        // 3. Leased Barge slot (`slot/.barge-root.json`) without env vars fails when
        //    `<slot>/test-target/.../oxide` is missing and ignores stale checkout binaries.
        let slot_dir = root.join("slot");
        std::fs::create_dir_all(&slot_dir).unwrap();
        std::fs::write(slot_dir.join(oxide_storage::storage::ROOT_MARKER), b"{}").unwrap();
        let slot_exe = slot_dir.join("build/debug/build/oxide-storage/abcd/out/oxide-abcd");
        let slot_bin = slot_dir.join("test-target/debug/oxide");
        let err = resolve_runner_exe(&slot_exe, None, None).unwrap_err();
        assert!(
            err.contains("slot/test-target/debug/oxide"),
            "expected missing slot test-target error, got: {err}"
        );
        std::fs::create_dir_all(slot_bin.parent().unwrap()).unwrap();
        std::fs::write(&slot_bin, b"current").unwrap();
        assert_eq!(resolve_runner_exe(&slot_exe, None, None).unwrap(), slot_bin);

        // 4. Explicit CARGO_BUILD_BUILD_DIR + CARGO_TARGET_DIR (even with arbitrary
        //    names) ignores both stale checkout and stale `<slot>/test-target` when missing.
        let separated_build = root.join("custom-intermediates");
        let separated_exe = separated_build.join("debug/build/oxide-storage/abcd/out/oxide-abcd");
        let custom_target = root.join("custom-target");
        let custom_bin = custom_target.join("debug/oxide");
        let err = resolve_runner_exe(
            &separated_exe,
            Some(separated_build.as_os_str()),
            Some(custom_target.as_os_str()),
        )
        .unwrap_err();
        assert!(
            err.contains("custom-target/debug/oxide"),
            "expected missing explicit CARGO_TARGET_DIR error, got: {err}"
        );
        std::fs::create_dir_all(custom_bin.parent().unwrap()).unwrap();
        std::fs::write(&custom_bin, b"custom").unwrap();
        assert_eq!(
            resolve_runner_exe(
                &separated_exe,
                Some(separated_build.as_os_str()),
                Some(custom_target.as_os_str()),
            )
            .unwrap(),
            custom_bin
        );
    }

    // The subprocess runs the real Oxide command path with a test-only device
    // decision. Filesystem operations remain on the fixture's actual device.
    #[test]
    fn oxide_test_and_nextest_restore_temp_after_build() {
        use crate::cargo_layout::support::Fixture;
        let exe = std::env::current_exe().unwrap();
        let cargo_build_dir = std::env::var_os("CARGO_BUILD_BUILD_DIR");
        let cargo_target_dir = std::env::var_os("CARGO_TARGET_DIR");
        let runner_exe = resolve_runner_exe(
            &exe,
            cargo_build_dir.as_deref(),
            cargo_target_dir.as_deref(),
        )
        .unwrap_or_else(|error| panic!("{error}"));
        let commands = Command::new("cargo").arg("--list").output().unwrap();
        assert!(commands.status.success(), "cargo --list failed");
        let has_nextest = String::from_utf8_lossy(&commands.stdout)
            .lines()
            .any(|line| line.split_whitespace().next() == Some("nextest"));
        for mode in ["test", "nextest", "exec-test", "exec-nextest"] {
            if mode.contains("nextest") && !has_nextest {
                eprintln!("skipping {mode}: cargo-nextest is not installed");
                continue;
            }
            let fixture = Fixture::new("oxide-test-temp");
            let root = &fixture.0;
            let app = root.join("app");
            let caller = root.join("caller");
            std::fs::create_dir_all(app.join("src")).unwrap();
            std::fs::create_dir(&caller).unwrap();
            std::fs::create_dir(root.join("home")).unwrap();
            std::fs::write(
                app.join("Cargo.toml"),
                "[package]\nname='temp-probe'\nversion='0.1.0'\nedition='2021'\n",
            )
            .unwrap();
            std::fs::write(app.join("build.rs"), r#"fn main() { let tmp = std::env::var_os("TMPDIR").unwrap(); assert!(std::path::Path::new(&tmp).ends_with("scratch"), "build temp: {:?}", tmp); assert_ne!(Some(tmp), std::env::var_os("EXPECTED_CALLER")); }"#).unwrap();
            std::fs::write(app.join("src/lib.rs"), r#"#[test] fn temp() { for name in ["TMPDIR", "TMP", "TEMP"] { assert_eq!(std::env::var_os(name), std::env::var_os("EXPECTED_CALLER")); } }"#).unwrap();
            let mut child = Command::new(&exe);
            child
                .args([
                    "--exact",
                    "test_temp::tests::oxide_fixture_child",
                    "--nocapture",
                ])
                .current_dir(&app)
                .env("OXIDE_TEST_TEMP_CHILD", mode)
                .env("OXIDE_TEST_TEMP_INTERNAL_DEVICE", "1")
                .env("OXIDE_TEST_TEMP_RUNNER_EXE", &runner_exe)
                .env("OXIDE_TEST_HOME_FROM_ENV", "1")
                .env("OXIDE_VERBOSE", "1")
                .env("HOME", root.join("home"))
                .env("OXIDE_CONFIG", root.join("config.toml"))
                .env("OXIDE_POOL", root.join("pool"))
                .env("OXIDE_POOL_CREATE", "1")
                .env("OXIDE_POOL_CAP", "512MiB")
                .env("OXIDE_TEST_INTERNAL_ROOT", root)
                .env("TMPDIR", &caller)
                .env("TMP", &caller)
                .env("TEMP", &caller)
                .env("EXPECTED_CALLER", &caller)
                .env_remove("CARGO_TARGET_DIR")
                .env_remove("CARGO_BUILD_BUILD_DIR")
                .env_remove("CARGO_BUILD_TARGET")
                .env_remove("RUSTC_WRAPPER")
                .env_remove("RUSTC_WORKSPACE_WRAPPER")
                .env_remove("BARGE_WORK_DIR")
                .env_remove("BARGE_CACHE_DIR");
            // The outer suite may itself use Oxide's runner to restore RAM temp.
            // This fixture exercises a fresh command with no configured runner.
            for (name, _) in std::env::vars_os().filter(|(name, _)| runner_env(name)) {
                child.env_remove(name);
            }
            let output = child.output().unwrap();
            assert!(
                output.status.success(),
                "{mode}: stdout={} stderr={}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(stderr.contains("tests inherit"), "{mode}: {stderr}");
        }
    }

    #[test]
    fn oxide_fixture_child() {
        let Ok(mode) = std::env::var("OXIDE_TEST_TEMP_CHILD") else {
            return;
        };
        let args: &[&str] = match mode.as_str() {
            "test" => &["test", "--lib", "--offline"],
            "nextest" => &["nextest", "run", "--lib", "--offline"],
            "exec-test" => &["exec", "--", "cargo", "test", "--lib", "--offline"],
            "exec-nextest" => &[
                "exec",
                "--",
                "cargo",
                "nextest",
                "run",
                "--lib",
                "--offline",
            ],
            _ => panic!("unknown fixture mode {mode}"),
        };
        let args = args.iter().map(OsString::from).collect::<Vec<_>>();
        let _internal = crate::config::internal_fixture_scope();
        assert_eq!(crate::run(&args).unwrap(), 0);
    }

    #[test]
    fn invalid_and_same_device_keep_slot_or_inherited_temp() {
        use crate::cargo_layout::support::Fixture;
        let fixture = Fixture::new("test-temp-fallback");
        let pool = fixture.0.join("pool");
        let slot = pool.join("slot");
        std::fs::create_dir_all(&slot).unwrap();
        let identity = child_temp::Identity {
            store_id: "store".into(),
            slot_id: "slot".into(),
            incarnation: "1".into(),
            lease_id: "lease".into(),
        };
        let owned = child_temp::choose_with(None, &pool, &slot, &identity, usize::MAX).unwrap();
        let inherited = child_temp::Chosen::Inherited(std::fs::canonicalize(&fixture.0).unwrap());
        let invocation = cli::parse_leased("test", &[]).unwrap();
        let mut command = Command::new("cargo");
        let missing = fixture.0.join("missing").into_os_string();
        let outcome = apply_with(
            &invocation,
            &owned,
            &mut command,
            [Some(missing), None, None],
            false,
        )
        .unwrap();
        assert!(
            outcome.note.contains("caller TMPDIR is unusable"),
            "{outcome:?}"
        );
        assert_eq!(
            outcome.warning.as_deref(),
            Some("tests keep slot temp: caller TMPDIR is unusable")
        );
        assert!(!command.get_envs().any(|(name, _)| runner_env(name)));
        let outcome = apply_with(
            &invocation,
            &owned,
            &mut command,
            [Some(fixture.0.clone().into_os_string()), None, None],
            true,
        )
        .unwrap();
        assert!(
            outcome.note.contains("Cargo runner is configured"),
            "{outcome:?}"
        );
        assert_eq!(
            outcome.warning.as_deref(),
            Some("tests keep slot temp: a Cargo runner is configured or cannot be ruled out")
        );
        assert!(!command.get_envs().any(|(name, _)| runner_env(name)));
        let outcome = apply_with(
            &invocation,
            &inherited,
            &mut command,
            [Some(fixture.0.clone().into_os_string()), None, None],
            false,
        );
        assert!(outcome.is_none());
        assert!(!command.get_envs().any(|(name, _)| runner_env(name)));
    }

    #[test]
    fn configured_cargo_runner_warns_by_default_without_verbose() {
        use crate::cargo_layout::support::Fixture;
        let exe = std::env::current_exe().unwrap();
        let fixture = Fixture::new("oxide-test-temp-runner-warning");
        let root = &fixture.0;
        let app = root.join("app");
        let caller = root.join("caller");
        std::fs::create_dir_all(app.join("src")).unwrap();
        std::fs::create_dir(&caller).unwrap();
        std::fs::create_dir(root.join("home")).unwrap();
        std::fs::write(
            app.join("Cargo.toml"),
            "[package]\nname='temp-runner-warn'\nversion='0.1.0'\nedition='2021'\n",
        )
        .unwrap();
        std::fs::write(app.join("src/lib.rs"), "#[test] fn noop() {}\n").unwrap();
        let mut child = Command::new(&exe);
        child
            .args([
                "--exact",
                "test_temp::tests::oxide_fixture_child",
                "--nocapture",
            ])
            .current_dir(&app)
            .env("OXIDE_TEST_TEMP_CHILD", "test")
            .env("OXIDE_TEST_TEMP_INTERNAL_DEVICE", "1")
            .env("OXIDE_TEST_HOME_FROM_ENV", "1")
            .env_remove("OXIDE_VERBOSE")
            .env("HOME", root.join("home"))
            .env("OXIDE_CONFIG", root.join("config.toml"))
            .env("OXIDE_POOL", root.join("pool"))
            .env("OXIDE_POOL_CREATE", "1")
            .env("OXIDE_POOL_CAP", "512MiB")
            .env("OXIDE_TEST_INTERNAL_ROOT", root)
            .env("TMPDIR", &caller)
            .env("TMP", &caller)
            .env("TEMP", &caller)
            .env_remove("CARGO_TARGET_DIR")
            .env_remove("CARGO_BUILD_BUILD_DIR")
            .env_remove("CARGO_BUILD_TARGET")
            .env_remove("RUSTC_WRAPPER")
            .env_remove("RUSTC_WORKSPACE_WRAPPER")
            .env_remove("BARGE_WORK_DIR")
            .env_remove("BARGE_CACHE_DIR")
            .env_remove("CARGO_TERM_COLOR")
            .env_remove("CLICOLOR_FORCE")
            .env_remove("NO_COLOR");
        for (name, _) in std::env::vars_os().filter(|(name, _)| runner_env(name)) {
            child.env_remove(name);
        }
        child.env("CARGO_BUILD_RUNNER", "true");
        let output = child.output().unwrap();
        assert!(
            output.status.success(),
            "stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains(
                "oxide: warning: tests keep slot temp: a Cargo runner is configured or cannot be ruled out"
            ),
            "expected default fallback warning without OXIDE_VERBOSE: {stderr}"
        );
        assert!(
            !stderr.contains("oxide: detail:") && !stderr.contains("oxide: temp:"),
            "routine verbose detail must stay hidden by default: {stderr}"
        );
    }

    #[test]
    fn unusable_temp_is_not_restored() {
        assert!(usable(OsStr::new("")).is_none());
        assert!(usable(OsStr::new("/this/path/does/not/exist")).is_none());
        assert!(usable(std::env::temp_dir().as_os_str()).is_some());
    }
}
