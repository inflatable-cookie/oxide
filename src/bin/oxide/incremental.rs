//! Effective Cargo incremental setting for slot compatibility.
use crate::{cargo_home, cli, wrapper};
use serde_json::Value;
use std::ffi::{OsStr, OsString};
use std::path::Path;

/// An empty discriminator preserves the pre-change recipe-default key.
/// Unknown settings share their own key, separate from either known value.
pub fn key_component(checkout: &Path, invocation: &cli::Invocation) -> String {
    let setting = resolve(checkout, invocation);
    if let Err(reason) = &setting {
        crate::summary::eprint_warning(&format!(
            "incremental setting unknown ({reason}); using an unknown-setting slot"
        ));
    }
    component(invocation.profile, setting.ok()).to_owned()
}

fn component(profile: cli::Profile, setting: Option<bool>) -> &'static str {
    match setting {
        Some(value) if value == (profile != cli::Profile::Release) => "",
        Some(true) => "true",
        Some(false) => "false",
        None => "unknown",
    }
}

fn env_bool(name: &str, numeric: bool) -> Result<Option<bool>, String> {
    std::env::var_os(name)
        .map(|value| parse_env(&value, numeric))
        .transpose()
        .map_err(|()| format!("{name} is malformed"))
}

fn parse_env(value: &OsStr, numeric: bool) -> Result<bool, ()> {
    match value.to_str() {
        Some("1") if numeric => Ok(true),
        Some("0") if numeric => Ok(false),
        Some("true") if !numeric => Ok(true),
        Some("false") if !numeric => Ok(false),
        _ => Err(()),
    }
}

fn field(doc: &Value, path: &[&str]) -> Result<Option<bool>, String> {
    let mut current = doc;
    for key in path {
        if !current.is_object() {
            return Err(format!("{} is not a table", path.join(".")));
        }
        match current.get(*key) {
            Some(value) => current = value,
            None => return Ok(None),
        }
    }
    current
        .as_bool()
        .map(Some)
        .ok_or_else(|| format!("{} is not a boolean", path.join(".")))
}

fn layer(docs: &[Value], path: &[&str]) -> Result<Option<bool>, String> {
    for doc in docs {
        if let Some(value) = field(doc, path)? {
            return Ok(Some(value));
        }
        if doc.get("include").is_some() {
            return Err("a Cargo config includes another file".into());
        }
    }
    Ok(None)
}

fn global_override(
    cli_docs: &[Value],
    env: Result<Option<bool>, String>,
) -> Result<Option<bool>, String> {
    if let Some(value) = layer(cli_docs, &["build", "incremental"])? {
        return Ok(Some(value));
    }
    env
}

fn top_override(
    value: Result<Option<bool>, String>,
    lower: impl FnOnce() -> Result<bool, String>,
) -> Result<bool, String> {
    match value? {
        Some(value) => Ok(value),
        None => lower(),
    }
}

fn resolve(checkout: &Path, invocation: &cli::Invocation) -> Result<bool, String> {
    top_override(env_bool("CARGO_INCREMENTAL", true), || {
        resolve_lower(checkout, invocation)
    })
}

/// A building `nextest` invocation (`run`, `list` or `archive`) whose Cargo
/// configuration Oxide can see (oxide#439, oxide#491): either
/// `oxide nextest …` itself or `oxide exec -- cargo nextest …`. Anything
/// else (another command, another tool, or a non-building nextest
/// subcommand such as `bench` or `show-config`) is `None` and keeps the
/// existing slot behaviour.
fn nextest_args(invocation: &cli::Invocation) -> Option<&[OsString]> {
    invocation.nextest_build_args()
}

/// Options of the building nextest subcommands whose separate value must not
/// be mistaken for a build flag (`-r`, `--release`, `--cargo-profile …`).
/// Most of them only change test execution; `--target` is keyed in the slot
/// key itself and `--config` is read as a Cargo layer by
/// [`resolve_for_profile`].
const NEXTEST_VALUE_FLAGS: &[&str] = &[
    "--archive-file",
    "--archive-format",
    "--bin",
    "--build-jobs",
    "--color",
    "--config",
    "--config-file",
    "--cargo-metadata",
    "--build-dir-remap",
    "--binaries-metadata",
    "--debugger",
    "--exclude",
    "--extract-to",
    "--failure-output",
    "--final-status-level",
    "--flaky-result",
    "--features",
    "-F",
    "--manifest-path",
    "--max-fail",
    "--message-format",
    "-T",
    "--no-tests",
    "--package",
    "-p",
    "--partition",
    "--platform-filter",
    "--profile",
    "-P",
    "--retries",
    "--rerun",
    "-R",
    "--run-ignored",
    "--show-progress",
    "--status-level",
    "--success-output",
    "--target",
    "--target-dir",
    "--target-dir-remap",
    "--bench",
    "--example",
    "--test",
    "--test-threads",
    "-j",
    "--jobs",
    "--tool-config-file",
    "--tracer",
    "--user-config-file",
    "--workspace-remap",
    "--zstd-level",
    "-E",
    "--filterset",
    "-Z",
];

/// The Cargo profile a modelable building `nextest` invocation builds
/// (oxide#439): the default is the `test` profile, so the run shares the
/// `test` slot class; `-r`/`--release` selects the `release` profile, and an
/// explicit `--cargo-profile` Oxide maps resolves the same way.
///
/// The nextest profile (`--profile`/`-P`, or `NEXTEST_PROFILE`) and the
/// nextest config files (`--config-file`, `--user-config-file`,
/// `--tool-config-file`) are ignored here (oxide#491): they select
/// test-execution settings only. Nextest's repository-configuration schema
/// (`CustomProfileImpl`, `additionalProperties: false`, verified against
/// cargo-nextest 0.9.145 `help repo-config` and `self schema repo-config`)
/// has no Cargo build setting at all — its profile keys cover filters,
/// timeouts, retries, thread counts, reporting, archive includes, scripts
/// and test groups. The build is chosen by `--cargo-profile` and its
/// `-r`/`--release` alias alone. Anything else the run selects that Oxide
/// cannot model keeps the unknown-setting slot.
pub(crate) fn nextest_cargo_profile(args: &[OsString]) -> Result<&'static str, String> {
    let mut cargo_profile = None;
    let mut release = false;
    let mut rest = args.iter().skip(1);
    while let Some(argument) = rest.next() {
        let Some(text) = argument.to_str() else {
            continue;
        };
        if text == "--" {
            break;
        }
        // Nextest's own release aliases select Cargo's release profile, the
        // same way `--cargo-profile release` does (oxide#439).
        if text == "-r" || text == "--release" {
            release = true;
            continue;
        }
        if text == "--cargo-profile" {
            let value = rest
                .next()
                .and_then(|value| value.to_str())
                .ok_or_else(|| "nextest --cargo-profile needs a value".to_owned())?;
            cargo_profile = Some(map_nextest_cargo_profile(value)?);
            continue;
        }
        if let Some(value) = text.strip_prefix("--cargo-profile=") {
            cargo_profile = Some(map_nextest_cargo_profile(value)?);
            continue;
        }
        // Execution-only options: consume a separate value so it cannot be
        // mistaken for a build flag. `--flag=value` forms and attached
        // short values (`-Pci`) need no consumption.
        if NEXTEST_VALUE_FLAGS.contains(&text) {
            rest.next();
        }
    }
    match (cargo_profile, release) {
        (Some(profile), false) => Ok(profile),
        (None, true) => Ok("release"),
        (None, false) => Ok("test"),
        (Some(_), true) => Err(
            "nextest --release conflicts with --cargo-profile; Oxide cannot model the combination"
                .into(),
        ),
    }
}

/// The `--cargo-profile` values Oxide maps onto its own incremental layers.
/// Anything else (a custom profile, or Cargo's version-dependent native
/// `debug` profile) keeps the unknown-setting slot.
fn map_nextest_cargo_profile(value: &str) -> Result<&'static str, String> {
    match value {
        "dev" => Ok("dev"),
        "test" => Ok("test"),
        "release" => Ok("release"),
        "bench" => Ok("bench"),
        _ => Err(format!(
            "nextest --cargo-profile {value} chooses a Cargo profile Oxide cannot model"
        )),
    }
}

fn resolve_lower(checkout: &Path, invocation: &cli::Invocation) -> Result<bool, String> {
    if let Some(args) = nextest_args(invocation) {
        // A building `nextest` invocation Oxide can see resolves its Cargo
        // configuration the same way `test` does; anything it cannot model
        // keeps the unknown slot.
        return match nextest_cargo_profile(args) {
            Ok(profile) => resolve_for_profile(checkout, args, profile),
            Err(reason) => Err(reason),
        };
    }
    // An external tool may supply its own --config and profile.
    if !cli::reads_config_args(&invocation.command) {
        return Err("external command chooses its Cargo configuration".into());
    }
    let profile = if invocation.profile == cli::Profile::Release {
        "release"
    } else if invocation.command == "bench" && !invocation.explicit_profile {
        "bench"
    } else if invocation.command == "test" {
        "test"
    } else {
        "dev"
    };
    resolve_for_profile(checkout, &invocation.cargo_args[..], profile)
}

fn resolve_for_profile(checkout: &Path, args: &[OsString], profile: &str) -> Result<bool, String> {
    let mut cli_docs = Vec::new();
    for config in wrapper::config_values(args)?.iter().rev() {
        cli_docs.push(toml::from_str(config).map_err(|_| "cannot parse --config".to_owned())?);
    }
    if let Some(value) = global_override(&cli_docs, env_bool("CARGO_BUILD_INCREMENTAL", false))? {
        return Ok(value);
    }
    let cwd = std::env::current_dir().map_err(|_| "cannot read cwd".to_owned())?;
    let home = cargo_home::resolve()?;
    // `config_files` is the one walk Cargo's own choice of files is read
    // through: every existing layer it would read is either returned or
    // refused, so no second inspection pass can find an unclassified one.
    let files = wrapper::config_files(&cwd, &home)?;
    let mut docs = Vec::new();
    for path in files {
        docs.push(cargo_home::read_config(&path)?);
    }
    if let Some(value) = layer(&docs, &["build", "incremental"])? {
        return Ok(value);
    }
    let base = match profile {
        "test" => "dev",
        "bench" => "release",
        other => other,
    };
    let manifest = cargo_home::read_config(&checkout.join("Cargo.toml"))?;
    for name in [profile, base] {
        let env = format!("CARGO_PROFILE_{}_INCREMENTAL", name.to_ascii_uppercase());
        if let Some(value) = layer(&cli_docs, &["profile", name, "incremental"])? {
            return Ok(value);
        }
        if let Some(value) = env_bool(&env, false)? {
            return Ok(value);
        }
        if let Some(value) = layer(&docs, &["profile", name, "incremental"])? {
            return Ok(value);
        }
        if let Some(value) = field(&manifest, &["profile", name, "incremental"])? {
            return Ok(value);
        }
        if name == base {
            break;
        }
    }
    Ok(base == "dev")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn component_preserves_defaults_and_partitions_unknown() {
        for profile in [cli::Profile::Quick, cli::Profile::Debug] {
            assert_eq!(component(profile, Some(true)), "");
            assert_eq!(component(profile, Some(false)), "false");
            assert_eq!(component(profile, None), "unknown");
            assert_eq!(component(profile, None), component(profile, None));
        }
        assert_eq!(component(cli::Profile::Release, Some(false)), "");
        assert_eq!(component(cli::Profile::Release, Some(true)), "true");
        assert_eq!(component(cli::Profile::Release, None), "unknown");
    }

    #[test]
    fn global_incremental_precedes_build_config_and_profile() {
        use std::ffi::OsString;
        use std::fs;
        use std::process::Command;

        if let Some(case) = std::env::var_os("OXIDE_TEST_INCREMENTAL_CASE") {
            let root = std::env::current_dir().unwrap();
            let args = if case == "profile" {
                Vec::new()
            } else {
                vec![
                    OsString::from("--config"),
                    OsString::from("build.incremental=false"),
                ]
            };
            let invocation = cli::parse_leased("build", &args).unwrap();
            let expected = case == "env-on" || case == "profile";
            assert_eq!(resolve(&root, &invocation).unwrap(), expected);
            return;
        }

        let base = crate::test_fixture::task_scratch_dir();
        let root = base.join(format!(
            "incremental-{}",
            crate::prune::fresh_nonce().unwrap()
        ));
        fs::create_dir(&root).unwrap();
        let home = root.join("cargo-home");
        fs::create_dir(&home).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[profile.dev]\nincremental = true\n",
        )
        .unwrap();
        for case in ["env-on", "env-off", "config", "profile"] {
            let mut child = Command::new(std::env::current_exe().unwrap());
            child
                .args([
                    "--exact",
                    "incremental::tests::global_incremental_precedes_build_config_and_profile",
                    "--test-threads=1",
                ])
                .current_dir(&root)
                .env_clear()
                .env("HOME", &root)
                .env("CARGO_HOME", &home)
                .env("OXIDE_TEST_INCREMENTAL_CASE", case);
            if case == "env-on" {
                child.env("CARGO_INCREMENTAL", "1");
            }
            if case == "env-off" {
                child.env("CARGO_INCREMENTAL", "0");
            }
            let status = child.status().unwrap();
            assert!(status.success(), "precedence case {case}: {status}");
        }
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn configuration_layers_and_malformed_values() {
        let docs = [
            toml::from_str::<Value>("[build]\nincremental = false").unwrap(),
            toml::from_str::<Value>("[build]\nincremental = true").unwrap(),
        ];
        assert_eq!(
            layer(&docs, &["build", "incremental"]).unwrap(),
            Some(false)
        );
        assert_eq!(global_override(&docs, Ok(Some(true))).unwrap(), Some(false));
        assert_eq!(global_override(&[], Ok(Some(true))).unwrap(), Some(true));
        assert_eq!(global_override(&[], Ok(None)).unwrap(), None);
        assert!(!top_override(Ok(Some(false)), || Ok(true)).unwrap());
        assert!(top_override(Ok(None), || Ok(true)).unwrap());
        assert!(top_override(Err("malformed".into()), || Ok(true)).is_err());
        assert_eq!(parse_env(OsStr::new("1"), true), Ok(true));
        assert_eq!(parse_env(OsStr::new("0"), true), Ok(false));
        assert!(parse_env(OsStr::new("maybe"), true).is_err());
        let malformed = toml::from_str::<Value>("[build]\nincremental = 'yes'").unwrap();
        assert!(layer(&[malformed], &["build", "incremental"]).is_err());
    }

    fn nextest_os(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    /// oxide#439, oxide#491: the building subcommands (`run`/`r`, `list`,
    /// `archive`) are modelable, whether run directly (including with
    /// global options before the subcommand) or through
    /// `exec -- cargo nextest …`. Anything else keeps the existing
    /// unknown-setting slot behaviour.
    #[test]
    fn nextest_detection_covers_direct_and_exec_build_subcommands() {
        for given in [
            &["run"][..],
            &["r"],
            &["list"],
            &["archive", "--archive-file", "a.tar.zst"],
            &["--profile", "ci", "run"],
            &["-Pci", "list"],
            &[
                "--config-file",
                "nextest.toml",
                "archive",
                "--archive-file",
                "a.tar.zst",
            ],
        ] {
            let invocation = cli::parse_leased("nextest", &nextest_os(given)).unwrap();
            assert!(nextest_args(&invocation).is_some(), "{given:?}");
        }
        for given in [
            nextest_os(&["--", "cargo", "nextest", "run"]),
            nextest_os(&["--", "cargo", "+nightly", "nextest", "r"]),
            nextest_os(&["--", "cargo", "nextest", "list", "--profile", "ci"]),
            nextest_os(&["--", "cargo", "nextest", "archive", "--profile", "ci"]),
            nextest_os(&["--", "cargo", "nextest", "--profile", "ci", "run"]),
        ] {
            let exec = cli::parse_exec(&given).unwrap().unwrap();
            assert!(nextest_args(&exec).is_some(), "{given:?}");
        }
        for given in [
            &["bench"][..],
            &["b"],
            &["show-config", "test-profiles"],
            &["unknown"],
        ] {
            let invocation = cli::parse_leased("nextest", &nextest_os(given)).unwrap();
            assert!(nextest_args(&invocation).is_none(), "{given:?}");
        }
        for other in [
            nextest_os(&["--", "cargo", "test"]),
            nextest_os(&["--", "cargo", "nextest", "bench"]),
            nextest_os(&["--", "npm", "run", "nextest"]),
        ] {
            let exec = cli::parse_exec(&other).unwrap().unwrap();
            assert!(nextest_args(&exec).is_none(), "{other:?}");
        }
        let check = cli::parse_leased("check", &nextest_os(&[])).unwrap();
        assert!(nextest_args(&check).is_none());
    }

    /// oxide#439, oxide#491: the Cargo profile comes from `--cargo-profile`
    /// (or `-r`/`--release`) alone. The nextest profile
    /// (`--profile`/`-P`) and the nextest config files select
    /// test-execution settings only, so they never change the mapping; an
    /// unmapped `--cargo-profile`, a missing value, or `--release` combined
    /// with `--cargo-profile` keeps the unknown slot. Flags after `--`
    /// belong to the test binary.
    #[test]
    fn nextest_profile_mapping_and_unknown_triggers() {
        let profile = |args: &[&str]| nextest_cargo_profile(&nextest_os(args));
        for subcommand in ["run", "r", "list", "archive"] {
            assert_eq!(
                profile(&["nextest", subcommand]),
                Ok("test"),
                "{subcommand}"
            );
        }
        for mapped in ["dev", "test", "release", "bench"] {
            assert_eq!(
                profile(&["nextest", "run", "--cargo-profile", mapped]),
                Ok(mapped)
            );
            assert_eq!(
                profile(&["nextest", "run", &format!("--cargo-profile={mapped}")]),
                Ok(mapped)
            );
            assert_eq!(
                profile(&["nextest", "list", "--cargo-profile", mapped]),
                Ok(mapped)
            );
            assert_eq!(
                profile(&["nextest", "archive", &format!("--cargo-profile={mapped}")]),
                Ok(mapped)
            );
        }
        assert!(profile(&["nextest", "run", "--cargo-profile", "custom"]).is_err());
        assert!(profile(&["nextest", "run", "--cargo-profile=custom"]).is_err());
        assert!(profile(&["nextest", "run", "--cargo-profile", "debug"]).is_err());
        assert!(profile(&["nextest", "run", "--cargo-profile"]).is_err());
        // Nextest's own release aliases select the release profile, and a
        // release alias combined with `--cargo-profile` keeps the unknown
        // slot. A `-r` after `--` belongs to the test binary.
        assert_eq!(profile(&["nextest", "run", "--release"]), Ok("release"));
        assert_eq!(profile(&["nextest", "run", "-r"]), Ok("release"));
        assert_eq!(profile(&["nextest", "list", "--release"]), Ok("release"));
        assert_eq!(profile(&["nextest", "archive", "-r"]), Ok("release"));
        assert!(profile(&["nextest", "run", "--release", "--cargo-profile", "dev"]).is_err());
        assert!(profile(&["nextest", "run", "-r", "--cargo-profile=release"]).is_err());
        assert_eq!(profile(&["nextest", "run", "--", "-r"]), Ok("test"));
        // oxide#491: an explicit nextest profile or config file is
        // execution-only, in every position and spelling, for every
        // building subcommand.
        for execution in [
            nextest_os(&["nextest", "run", "--profile", "ci"]),
            nextest_os(&["nextest", "run", "--profile=ci"]),
            nextest_os(&["nextest", "run", "-P", "ci"]),
            nextest_os(&["nextest", "run", "-Pci"]),
            nextest_os(&["nextest", "run", "--config-file", "nextest.toml"]),
            nextest_os(&["nextest", "run", "--config-file=nextest.toml"]),
            nextest_os(&["nextest", "run", "--user-config-file", "user.toml"]),
            nextest_os(&["nextest", "run", "--user-config-file=none"]),
            nextest_os(&[
                "nextest",
                "run",
                "--tool-config-file",
                "tool:/abs/path.toml",
            ]),
            nextest_os(&["nextest", "list", "--profile", "ci"]),
            nextest_os(&[
                "nextest",
                "archive",
                "--profile",
                "ci",
                "--archive-file",
                "a.zst",
            ]),
            nextest_os(&["nextest", "--profile", "ci", "run"]),
            nextest_os(&["nextest", "-P", "ci", "list"]),
        ] {
            assert_eq!(
                nextest_cargo_profile(&execution),
                Ok("test"),
                "{execution:?}"
            );
        }
        // The nextest profile never overrides the Cargo profile: with
        // `--cargo-profile release` the build is still the release build.
        assert_eq!(
            profile(&[
                "nextest",
                "run",
                "--profile",
                "ci",
                "--cargo-profile",
                "release"
            ]),
            Ok("release")
        );
        assert_eq!(
            profile(&["nextest", "run", "--profile=ci", "--cargo-profile=dev"]),
            Ok("dev")
        );
        assert_eq!(
            profile(&["nextest", "list", "-P", "ci", "--release"]),
            Ok("release")
        );
        assert!(profile(&[
            "nextest",
            "run",
            "--profile",
            "ci",
            "--cargo-profile",
            "custom"
        ])
        .is_err());
        assert!(profile(&[
            "nextest",
            "run",
            "--profile",
            "ci",
            "--release",
            "--cargo-profile",
            "dev"
        ])
        .is_err());
        // Flags after `--` belong to the test binary.
        assert_eq!(
            profile(&["nextest", "run", "--", "--profile", "ci"]),
            Ok("test")
        );
        // A lowercase `-p` selects packages, not a nextest profile, and its
        // value is never a build flag.
        assert_eq!(profile(&["nextest", "run", "-p", "app"]), Ok("test"));
        assert_eq!(profile(&["nextest", "run", "-p", "release"]), Ok("test"));
        assert_eq!(
            profile(&["nextest", "run", "--profile", "release"]),
            Ok("test")
        );
    }

    /// oxide#439, oxide#491: plain `nextest run` and
    /// `exec -- cargo nextest run` share the `test` slot component, and so
    /// do `run --profile ci`, `list`, `archive` and a run under
    /// `NEXTEST_PROFILE`; a custom `--cargo-profile` keeps `unknown`;
    /// `--cargo-profile release` (with or without a nextest profile)
    /// records its own known release component; `CARGO_INCREMENTAL` still
    /// wins. The fixture runs in a subprocess with a clean environment,
    /// like the precedence test above.
    #[test]
    fn nextest_run_shares_the_test_slot_class() {
        use std::fs;
        use std::process::Command;

        if let Some(case) = std::env::var_os("OXIDE_TEST_NEXTEST_SLOT") {
            let root = std::env::current_dir().unwrap();
            let test = cli::parse_leased("test", &[]).unwrap();
            let baseline = resolve(&root, &test).unwrap();
            // `CARGO_INCREMENTAL=0` flips the `test` baseline too, so the
            // run shares the flipped component instead of the default.
            let expected = if case == "env" { "false" } else { "" };
            assert_eq!(baseline, expected != "false");
            assert_eq!(key_component(&root, &test), expected);
            if case == "plain" {
                let run = cli::parse_leased("nextest", &nextest_os(&["run"])).unwrap();
                assert_eq!(
                    resolve(&root, &run).unwrap(),
                    resolve(&root, &test).unwrap()
                );
                assert_eq!(key_component(&root, &run), expected);
            } else if case == "exec" {
                let exec = cli::parse_exec(&nextest_os(&["--", "cargo", "nextest", "run"]))
                    .unwrap()
                    .unwrap();
                assert_eq!(
                    resolve(&root, &exec).unwrap(),
                    resolve(&root, &test).unwrap()
                );
                assert_eq!(key_component(&root, &exec), expected);
            } else if case == "custom" {
                let run = cli::parse_leased(
                    "nextest",
                    &nextest_os(&["run", "--cargo-profile", "custom"]),
                )
                .unwrap();
                assert!(resolve(&root, &run).is_err());
                assert_eq!(key_component(&root, &run), "unknown");
            } else if case == "env" {
                let run = cli::parse_leased("nextest", &nextest_os(&["run"])).unwrap();
                assert!(!resolve(&root, &run).unwrap());
                assert_eq!(key_component(&root, &run), "false");
            } else if case == "release" {
                // Nextest's release alias resolves from the release layers,
                // not the test default, so it records its own known component.
                let run = cli::parse_leased("nextest", &nextest_os(&["run", "--release"])).unwrap();
                assert!(!resolve(&root, &run).unwrap());
                assert_ne!(key_component(&root, &run), expected);
                assert_eq!(key_component(&root, &run), "false");
            } else if case == "profile" || case == "env-profile" {
                // oxide#491: an explicit nextest profile (flag here, or
                // `NEXTEST_PROFILE` in the environment for `env-profile`)
                // leases the same shared test slot as a plain run.
                let run = cli::parse_leased(
                    "nextest",
                    &nextest_os(if case == "profile" {
                        &["run", "--profile", "ci"][..]
                    } else {
                        &["run"][..]
                    }),
                )
                .unwrap();
                assert_eq!(
                    resolve(&root, &run).unwrap(),
                    resolve(&root, &test).unwrap()
                );
                assert_eq!(key_component(&root, &run), expected);
            } else if case == "profile-release" || case == "cargo-profile-release" {
                // `--cargo-profile release` still selects the release slot,
                // with or without an explicit nextest profile.
                let given: &[&str] = if case == "profile-release" {
                    &["run", "--profile", "ci", "--cargo-profile", "release"]
                } else {
                    &["run", "--cargo-profile", "release"]
                };
                let run = cli::parse_leased("nextest", &nextest_os(given)).unwrap();
                assert!(!resolve(&root, &run).unwrap());
                assert_ne!(key_component(&root, &run), expected);
                assert_eq!(key_component(&root, &run), "false");
            } else if case == "list-profile" || case == "archive-profile" {
                let given: &[&str] = if case == "list-profile" {
                    &["list", "--profile", "ci"]
                } else {
                    &["archive", "--profile", "ci", "--archive-file", "a.tar.zst"]
                };
                let run = cli::parse_leased("nextest", &nextest_os(given)).unwrap();
                assert_eq!(
                    resolve(&root, &run).unwrap(),
                    resolve(&root, &test).unwrap()
                );
                assert_eq!(key_component(&root, &run), expected);
            } else if case == "exec-profile" {
                let exec = cli::parse_exec(&nextest_os(&[
                    "--",
                    "cargo",
                    "nextest",
                    "run",
                    "--profile",
                    "ci",
                ]))
                .unwrap()
                .unwrap();
                assert_eq!(
                    resolve(&root, &exec).unwrap(),
                    resolve(&root, &test).unwrap()
                );
                assert_eq!(key_component(&root, &exec), expected);
            } else {
                panic!("unknown slot case: {case:?}");
            }
            return;
        }

        let base = crate::test_fixture::task_scratch_dir();
        let root = base.join(format!(
            "nextest-slot-{}",
            crate::prune::fresh_nonce().unwrap()
        ));
        fs::create_dir(&root).unwrap();
        let home = root.join("cargo-home");
        fs::create_dir(&home).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[profile.dev]\nincremental = true\n",
        )
        .unwrap();
        for case in [
            "plain",
            "exec",
            "custom",
            "env",
            "release",
            "profile",
            "env-profile",
            "profile-release",
            "cargo-profile-release",
            "list-profile",
            "archive-profile",
            "exec-profile",
        ] {
            let mut child = Command::new(std::env::current_exe().unwrap());
            child
                .args([
                    "--exact",
                    "incremental::tests::nextest_run_shares_the_test_slot_class",
                    "--test-threads=1",
                ])
                .current_dir(&root)
                .env_clear()
                .env("HOME", &root)
                .env("CARGO_HOME", &home)
                .env("OXIDE_TEST_NEXTEST_SLOT", case);
            if case == "env" {
                child.env("CARGO_INCREMENTAL", "0");
            }
            if case == "env-profile" {
                child.env("NEXTEST_PROFILE", "ci");
            }
            let status = child.status().unwrap();
            assert!(status.success(), "slot case {case}: {status}");
        }
        fs::remove_dir_all(&root).unwrap();
    }
}
