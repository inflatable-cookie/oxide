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
    (std::fs::metadata(&path).ok()?.is_dir() && child_temp::writable(&path)).then_some(path)
}

fn is_test(invocation: &cli::Invocation) -> bool {
    if invocation.command == "test" {
        return true;
    }
    let args = if invocation.command == "nextest" {
        &invocation.cargo_args[..]
    } else if invocation.command == "exec" {
        let Some((program, args)) = invocation.tool.split_first() else {
            return false;
        };
        if Path::new(program).file_name() != Some(OsStr::new("cargo")) {
            return false;
        }
        let args = if args
            .first()
            .is_some_and(|arg| arg.to_string_lossy().starts_with('+'))
        {
            &args[1..]
        } else {
            args
        };
        args
    } else {
        return false;
    };
    matches!(args.first().and_then(|v| v.to_str()), Some("test"))
        || (args.first().is_some_and(|v| v == "nextest")
            && args.get(1).is_some_and(|v| v == "run" || v == "r"))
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
    if !is_test(invocation) || !matches!(chosen, child_temp::Chosen::Oxide(_)) {
        return None;
    }
    let values = child_temp::VARIABLES.map(std::env::var_os);
    let Some(temp) = values[0].as_deref().and_then(usable) else {
        return Some("tests keep slot temp: caller TMPDIR is unusable".into());
    };
    let args = if invocation.command == "exec" {
        &invocation.tool[..]
    } else {
        &invocation.cargo_args[..]
    };
    if configured(args) {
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
    let Ok(exe) = std::env::current_exe() else {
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
            assert!(is_test(&invocation), "{command} {options:?}");
        }
        assert!(!is_test(
            &cli::parse_leased("nextest", &args(&["list"])).unwrap()
        ));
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
        let note = apply(&invocation, &chosen, &mut command).unwrap();
        assert!(note.starts_with("tests inherit "), "{note}");
        assert!(command.get_envs().any(|(name, value)| runner_env(name)
            && value.is_some_and(|v| v.to_string_lossy().contains(RUNNER_ARG))));
    }

    #[test]
    fn unusable_temp_is_not_restored() {
        assert!(usable(OsStr::new("")).is_none());
        assert!(usable(OsStr::new("/this/path/does/not/exist")).is_none());
        assert!(usable(std::env::temp_dir().as_os_str()).is_some());
    }
}
