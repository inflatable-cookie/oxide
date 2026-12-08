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

/// Configure the test-only runner, or explain why the slot temp is retained.
pub(crate) fn apply(
    invocation: &cli::Invocation,
    chosen: &child_temp::Chosen,
    command: &mut Command,
) -> Option<String> {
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
) -> Option<String> {
    if invocation.test_args().is_none() || !matches!(chosen, child_temp::Chosen::Oxide(_)) {
        return None;
    }
    let Some(value) = values[0].as_deref() else {
        return Some("tests keep slot temp: caller TMPDIR is unset".into());
    };
    let Some(temp) = usable(value) else {
        return Some("tests keep slot temp: caller TMPDIR is unusable".into());
    };
    let args = if invocation.command == "exec" {
        &invocation.tool[..]
    } else {
        &invocation.cargo_args[..]
    };
    if runner_configured {
        return Some(
            "tests keep slot temp: a Cargo runner is configured or cannot be ruled out".into(),
        );
    }
    // Cargo resolves the host when --target is absent. Refuse ambiguous target
    // configurations rather than silently injecting a runner for the wrong one.
    let mut rustc = Command::new(std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()));
    rustc.arg("-vV");
    let Ok(output) = cargo_home::bounded_stdout(rustc, std::time::Duration::from_secs(10), 4096)
    else {
        return Some("tests keep slot temp: cannot determine the Rust host".into());
    };
    let text = String::from_utf8_lossy(&output);
    let Some(host) = text.lines().find_map(|line| line.strip_prefix("host: ")) else {
        return Some("tests keep slot temp: cannot determine the Rust host".into());
    };
    #[cfg(test)]
    let exe = std::env::var_os("OXIDE_TEST_TEMP_RUNNER_EXE")
        .map(std::path::PathBuf::from)
        .map_or_else(std::env::current_exe, Ok);
    #[cfg(not(test))]
    let exe = std::env::current_exe();
    let Ok(exe) = exe else {
        return Some("tests keep slot temp: cannot find Oxide runner".into());
    };
    let Some(exe) = exe.to_str().filter(|v| !v.chars().any(char::is_whitespace)) else {
        return Some(
            "tests keep slot temp: Oxide runner path contains whitespace or is not UTF-8".into(),
        );
    };
    let mut targets = invocation.targets.clone();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--" {
            break;
        }
        if arg == "--target" {
            let Some(target) = iter.next().and_then(|v| v.to_str()) else {
                return Some("tests keep slot temp: unknown Cargo target".into());
            };
            targets.push(target.to_owned());
        } else if let Some(target) = arg.to_str().and_then(|v| v.strip_prefix("--target=")) {
            targets.push(target.to_owned());
        }
    }
    if let Some(target) = std::env::var_os("CARGO_BUILD_TARGET") {
        let Some(target) = target.to_str() else {
            return Some("tests keep slot temp: unknown Cargo target".into());
        };
        targets.push(target.to_owned());
    }
    targets.push(host.to_owned());
    for target in &targets {
        if !target
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Some("tests keep slot temp: unsupported Cargo target".into());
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
    let suffix = if unusable_alias {
        "; unusable caller temp values keep slot temp"
    } else {
        ""
    };
    Some(format!(
        "tests inherit {}{suffix}",
        wrapper::shown(&temp.to_string_lossy())
    ))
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
        let note = apply_with(&invocation, &chosen, &mut command, values, false).unwrap();
        assert!(note.starts_with("tests inherit "), "{note}");
        assert!(command.get_envs().any(|(name, value)| runner_env(name)
            && value.is_some_and(|v| v.to_string_lossy().contains(RUNNER_ARG))));
    }

    fn resolve_runner_exe(
        exe: &Path,
        cargo_target_dir: Option<&OsStr>,
    ) -> Result<std::path::PathBuf, String> {
        let candidate = if exe
            .parent()
            .is_some_and(|parent| parent.file_name() == Some(OsStr::new("deps")))
        {
            exe.parent()
                .and_then(Path::parent)
                .map(|dir| dir.join("oxide"))
        } else {
            // Cargo 1.100 layout v2 places unit-test binaries under
            // `<root>/<rel>/build/<pkg>/<hash>/out/<bin>`. In monolithic builds
            // `<root>` is `<target>`, so `oxide` sits in `<dir>/oxide`; when Oxide
            // separates `CARGO_BUILD_BUILD_DIR=<slot>/build`, `<root>` is `build/`
            // and final binaries sit in `<target>/<rel>/oxide` (`<slot>/test-target`).
            let profile_dir = exe
                .parent()
                .filter(|dir| dir.file_name() == Some(OsStr::new("out")))
                .and_then(Path::parent)
                .and_then(Path::parent)
                .and_then(Path::parent)
                .filter(|dir| dir.file_name() == Some(OsStr::new("build")))
                .and_then(Path::parent);
            profile_dir.and_then(|dir| {
                let nearest_root = dir.ancestors().skip(1).find(|ancestor| {
                    matches!(
                        ancestor.file_name().and_then(OsStr::to_str),
                        Some("target" | "build")
                    )
                });
                let separated_build = nearest_root
                    .filter(|root| root.file_name() == Some(OsStr::new("build")))
                    .filter(|_| !cargo_target_dir.is_some_and(|td| dir.starts_with(td)));
                if let Some(outer_build) = separated_build {
                    let rel = dir.strip_prefix(outer_build).ok()?;
                    if let Some(target_dir) = cargo_target_dir {
                        Some(Path::new(target_dir).join(rel).join("oxide"))
                    } else {
                        outer_build
                            .parent()
                            .map(|slot| slot.join("test-target").join(rel).join("oxide"))
                    }
                } else {
                    Some(dir.join("oxide"))
                }
            })
        };

        let Some(runner_exe) = candidate else {
            return Err(format!(
                "cannot resolve built oxide binary from test executable {}",
                exe.display()
            ));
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

        // 1. Monolithic checkout/custom target layouts (both v1 `deps/` and v2 `build/.../out/`)
        //    resolve `<target>/<profile>/oxide` only, even under an ancestor named `build`.
        let std_target_bin = root.join("checkout/target/debug/oxide");
        let std_deps_exe = root.join("checkout/target/debug/deps/oxide-1234");
        let std_v2_exe = root.join("checkout/target/debug/build/oxide-storage/abcd/out/oxide-abcd");
        assert_eq!(
            resolve_runner_exe(&std_deps_exe, None).unwrap(),
            std_target_bin
        );
        assert_eq!(
            resolve_runner_exe(&std_v2_exe, None).unwrap(),
            std_target_bin
        );

        let repo_under_build_bin = root.join("build/repo/target/debug/oxide");
        let repo_under_build_exe =
            root.join("build/repo/target/debug/build/oxide-storage/abcd/out/oxide-abcd");
        std::fs::create_dir_all(repo_under_build_bin.parent().unwrap()).unwrap();
        std::fs::write(&repo_under_build_bin, b"repo-under-build").unwrap();
        assert_eq!(
            resolve_runner_exe(&repo_under_build_exe, None).unwrap(),
            repo_under_build_bin
        );

        let missing_custom_exe =
            root.join("custom/out/debug/build/oxide-storage/abcd/out/oxide-abcd");
        let err = resolve_runner_exe(&missing_custom_exe, None).unwrap_err();
        assert!(
            err.contains("custom/out/debug/oxide"),
            "expected missing custom target error, got: {err}"
        );

        // 2. Leased <slot>/build/.../out layout fails when <slot>/test-target/.../oxide
        //    is absent even though a stale checkout binary exists, and succeeds once present.
        let slot_exe = root.join("slot/build/debug/build/oxide-storage/abcd/out/oxide-abcd");
        let slot_bin = root.join("slot/test-target/debug/oxide");
        let err = resolve_runner_exe(&slot_exe, None).unwrap_err();
        assert!(
            err.contains("slot/test-target/debug/oxide"),
            "expected missing slot test-target error, got: {err}"
        );
        std::fs::create_dir_all(slot_bin.parent().unwrap()).unwrap();
        std::fs::write(&slot_bin, b"current").unwrap();
        assert_eq!(resolve_runner_exe(&slot_exe, None).unwrap(), slot_bin);

        // 3. Explicit CARGO_TARGET_DIR with separated build dir ignores both stale checkout
        //    and stale <slot>/test-target when its own oxide binary is missing.
        let custom_target = root.join("custom-target");
        let custom_bin = custom_target.join("debug/oxide");
        let err = resolve_runner_exe(&slot_exe, Some(custom_target.as_os_str())).unwrap_err();
        assert!(
            err.contains("custom-target/debug/oxide"),
            "expected missing explicit CARGO_TARGET_DIR error, got: {err}"
        );
        std::fs::create_dir_all(custom_bin.parent().unwrap()).unwrap();
        std::fs::write(&custom_bin, b"custom").unwrap();
        assert_eq!(
            resolve_runner_exe(&slot_exe, Some(custom_target.as_os_str())).unwrap(),
            custom_bin
        );
    }

    // The subprocess runs the real Oxide command path with a test-only device
    // decision. Filesystem operations remain on the fixture's actual device.
    #[test]
    fn oxide_test_and_nextest_restore_temp_after_build() {
        use crate::cargo_layout::support::Fixture;
        let exe = std::env::current_exe().unwrap();
        let cargo_target_dir = std::env::var_os("CARGO_TARGET_DIR");
        let runner_exe = resolve_runner_exe(&exe, cargo_target_dir.as_deref())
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
                .env("OXIDE_TEST_TEMP_OTHER_DEVICE", "1")
                .env("OXIDE_TEST_TEMP_RUNNER_EXE", &runner_exe)
                .env("OXIDE_TEST_HOME_FROM_ENV", "1")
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
        let inherited = child_temp::choose_with(
            Some(fixture.0.clone().into_os_string()),
            &pool,
            &slot,
            &identity,
            usize::MAX,
        )
        .unwrap();
        let invocation = cli::parse_leased("test", &[]).unwrap();
        let mut command = Command::new("cargo");
        let missing = fixture.0.join("missing").into_os_string();
        let note = apply_with(
            &invocation,
            &owned,
            &mut command,
            [Some(missing), None, None],
            false,
        )
        .unwrap();
        assert!(note.contains("caller TMPDIR is unusable"), "{note}");
        assert!(!command.get_envs().any(|(name, _)| runner_env(name)));
        let note = apply_with(
            &invocation,
            &owned,
            &mut command,
            [Some(fixture.0.clone().into_os_string()), None, None],
            true,
        )
        .unwrap();
        assert!(note.contains("Cargo runner is configured"), "{note}");
        assert!(!command.get_envs().any(|(name, _)| runner_env(name)));
        let note = apply_with(
            &invocation,
            &inherited,
            &mut command,
            [Some(fixture.0.clone().into_os_string()), None, None],
            false,
        );
        assert!(note.is_none());
        assert!(!command.get_envs().any(|(name, _)| runner_env(name)));
    }

    #[test]
    fn unusable_temp_is_not_restored() {
        assert!(usable(OsStr::new("")).is_none());
        assert!(usable(OsStr::new("/this/path/does/not/exist")).is_none());
        assert!(usable(std::env::temp_dir().as_os_str()).is_some());
    }
}
