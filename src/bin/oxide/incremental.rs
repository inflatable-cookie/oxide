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
        eprintln!("oxide: incremental setting unknown ({reason}); using an unknown-setting slot");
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

/// A `nextest run` whose Cargo configuration Oxide can see (oxide#439):
/// either `oxide nextest run` itself or `oxide exec -- cargo nextest run`.
/// Anything else (another command, another tool, or a nextest subcommand
/// other than `run`) is `None` and keeps the existing slot behaviour.
fn nextest_args(invocation: &cli::Invocation) -> Option<&[OsString]> {
    if invocation.command == "nextest" {
        let (name, rest) = invocation.cargo_args.split_first()?;
        if name != "nextest" {
            return None;
        }
        if !rest
            .first()
            .and_then(|argument| argument.to_str())
            .is_some_and(|subcommand| matches!(subcommand, "run" | "r"))
        {
            return None;
        }
        return Some(&invocation.cargo_args[..]);
    }
    if invocation.command == "exec" {
        let (program, mut args) = invocation.tool.split_first()?;
        if Path::new(program).file_name()?.to_str()? != "cargo" {
            return None;
        }
        if let Some(toolchain) = args.first().and_then(|argument| argument.to_str()) {
            if let Some(name) = toolchain.strip_prefix('+') {
                if name.is_empty() {
                    return None;
                }
                args = &args[1..];
            }
        }
        let (name, rest) = args.split_first()?;
        if name != "nextest" {
            return None;
        }
        if !rest
            .first()
            .and_then(|argument| argument.to_str())
            .is_some_and(|subcommand| matches!(subcommand, "run" | "r"))
        {
            return None;
        }
        return Some(args);
    }
    None
}

/// The Cargo profile a modelable `nextest run` builds (oxide#439): the
/// default is the `test` profile, so the run shares the `test` slot class;
/// `-r`/`--release` selects the `release` profile, and an explicit
/// `--cargo-profile` Oxide maps resolves the same way. Anything the run
/// selects that Oxide cannot model keeps the unknown-setting slot.
fn nextest_cargo_profile(
    args: &[OsString],
    variable: &impl Fn(&str) -> Option<OsString>,
) -> Result<&'static str, String> {
    let mut cargo_profile = None;
    let mut release = false;
    let mut rest = args.iter().skip(2);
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
        // Nextest's own profile and config file may change the Cargo build
        // in ways Oxide does not model. `--user-config-file none` only
        // declines the user config, so it stays modelable.
        if text == "--profile"
            || text.starts_with("--profile=")
            || text.starts_with("-P")
            || text == "--config-file"
            || text.starts_with("--config-file=")
        {
            return Err(
                "nextest profile or config file chooses a Cargo configuration Oxide cannot model"
                    .into(),
            );
        }
        if text == "--user-config-file" {
            let value = rest
                .next()
                .and_then(|value| value.to_str())
                .ok_or_else(|| "nextest --user-config-file needs a value".to_owned())?;
            if value != "none" {
                return Err("nextest profile or config file chooses a Cargo configuration Oxide cannot model".into());
            }
            continue;
        }
        if let Some(value) = text.strip_prefix("--user-config-file=") {
            if value != "none" {
                return Err("nextest profile or config file chooses a Cargo configuration Oxide cannot model".into());
            }
        }
    }
    if variable("NEXTEST_PROFILE").is_some_and(|value| !value.is_empty()) {
        return Err(
            "nextest profile or config file chooses a Cargo configuration Oxide cannot model"
                .into(),
        );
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
        // A `nextest run` Oxide can see resolves its Cargo configuration the
        // same way `test` does; anything it cannot model keeps the unknown slot.
        return match nextest_cargo_profile(args, &|name| std::env::var_os(name)) {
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

        let base = std::env::var_os("OXIDE_TASK_SCRATCH_ROOT")
            .map_or_else(std::env::temp_dir, std::path::PathBuf::from);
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

    fn no_env(_: &str) -> Option<OsString> {
        None
    }

    /// oxide#439: only `run` (and its `r` alias) is modelable, whether run
    /// directly or through `exec -- cargo nextest run`. Anything else keeps
    /// the existing unknown-setting slot.
    #[test]
    fn nextest_detection_covers_direct_and_exec_runs_only() {
        let run = cli::parse_leased("nextest", &nextest_os(&["run"])).unwrap();
        assert!(nextest_args(&run).is_some());
        let alias = cli::parse_leased("nextest", &nextest_os(&["r"])).unwrap();
        assert!(nextest_args(&alias).is_some());
        let list = cli::parse_leased("nextest", &nextest_os(&["list"])).unwrap();
        assert!(nextest_args(&list).is_none());
        let exec = cli::parse_exec(&nextest_os(&["--", "cargo", "nextest", "run"]))
            .unwrap()
            .unwrap();
        assert!(nextest_args(&exec).is_some());
        let toolchain = cli::parse_exec(&nextest_os(&["--", "cargo", "+nightly", "nextest", "r"]))
            .unwrap()
            .unwrap();
        assert!(nextest_args(&toolchain).is_some());
        for other in [
            nextest_os(&["--", "cargo", "test"]),
            nextest_os(&["--", "cargo", "nextest", "list"]),
            nextest_os(&["--", "npm", "run", "nextest"]),
        ] {
            let exec = cli::parse_exec(&other).unwrap().unwrap();
            assert!(nextest_args(&exec).is_none(), "{other:?}");
        }
        let check = cli::parse_leased("check", &nextest_os(&[])).unwrap();
        assert!(nextest_args(&check).is_none());
    }

    /// oxide#439: no `--cargo-profile`, or one Oxide maps, resolves; a
    /// custom profile, an explicit nextest profile or config file, or
    /// `NEXTEST_PROFILE` keeps the unknown slot. Flags after `--` belong
    /// to the test binary.
    #[test]
    fn nextest_profile_mapping_and_unknown_triggers() {
        let profile = |args: &[&str]| nextest_cargo_profile(&nextest_os(args), &no_env);
        assert_eq!(profile(&["nextest", "run"]), Ok("test"));
        assert_eq!(profile(&["nextest", "r"]), Ok("test"));
        for mapped in ["dev", "test", "release", "bench"] {
            assert_eq!(
                profile(&["nextest", "run", "--cargo-profile", mapped]),
                Ok(mapped)
            );
            assert_eq!(
                profile(&["nextest", "run", &format!("--cargo-profile={mapped}")]),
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
        assert!(profile(&["nextest", "run", "--release", "--cargo-profile", "dev"]).is_err());
        assert!(profile(&["nextest", "run", "-r", "--cargo-profile=release"]).is_err());
        assert_eq!(profile(&["nextest", "run", "--", "-r"]), Ok("test"));
        for trigger in [
            nextest_os(&["nextest", "run", "--profile", "ci"]),
            nextest_os(&["nextest", "run", "--profile=ci"]),
            nextest_os(&["nextest", "run", "-P", "ci"]),
            nextest_os(&["nextest", "run", "-Pci"]),
            nextest_os(&["nextest", "run", "--config-file", "nextest.toml"]),
            nextest_os(&["nextest", "run", "--config-file=nextest.toml"]),
            nextest_os(&["nextest", "run", "--user-config-file", "user.toml"]),
        ] {
            assert!(
                nextest_cargo_profile(&trigger, &no_env).is_err(),
                "{trigger:?}"
            );
        }
        // Declining the user config and flags after `--` stay modelable.
        assert_eq!(
            profile(&["nextest", "run", "--user-config-file", "none"]),
            Ok("test")
        );
        assert_eq!(
            profile(&["nextest", "run", "--user-config-file=none"]),
            Ok("test")
        );
        assert_eq!(
            profile(&["nextest", "run", "--", "--profile", "ci"]),
            Ok("test")
        );
        // A lowercase `-p` selects packages, not a nextest profile.
        assert_eq!(profile(&["nextest", "run", "-p", "app"]), Ok("test"));
        let selected = |_: &str| Some(OsString::from("ci"));
        assert!(nextest_cargo_profile(&nextest_os(&["nextest", "run"]), &selected).is_err());
    }

    /// oxide#439: plain `nextest run` and `exec -- cargo nextest run` share
    /// the `test` slot component; a custom `--cargo-profile` keeps
    /// `unknown`; `--release` records its own known release component;
    /// `CARGO_INCREMENTAL` still wins. The fixture runs in a
    /// subprocess with a clean environment, like the precedence test above.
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
            } else {
                panic!("unknown slot case: {case:?}");
            }
            return;
        }

        let base = std::env::var_os("OXIDE_TASK_SCRATCH_ROOT")
            .map_or_else(std::env::temp_dir, std::path::PathBuf::from);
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
        for case in ["plain", "exec", "custom", "env", "release"] {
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
            let status = child.status().unwrap();
            assert!(status.success(), "slot case {case}: {status}");
        }
        fs::remove_dir_all(&root).unwrap();
    }
}
