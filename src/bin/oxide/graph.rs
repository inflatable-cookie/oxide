//! Cargo selections used as advisory, checkout-local slot affinity.

use crate::{cargo_home, cli, identity, wrapper};
use serde::{Deserialize, Serialize};
use std::ffi::OsString;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Class {
    BuildRun,
    Test,
    CheckClippy,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct Graph {
    pub class: Class,
    pub packages: Vec<String>,
    pub manifest: String,
    pub workspace: bool,
    pub exclude: Vec<String>,
    pub features: Vec<String>,
    pub all_features: bool,
    pub no_default_features: bool,
    pub targets: Vec<String>,
    pub units: Vec<String>,
    pub recipe: String,
}

impl Graph {
    pub(crate) fn resolve(
        invocation: &cli::Invocation,
        checkout: &Path,
        recipe: &str,
    ) -> Option<Self> {
        let args = invocation.visible_cargo_args()?;
        let command = args.first()?.to_str()?;
        let (class, cargo_profile) = match command {
            "build" | "run" if invocation.command != "exec" => (Class::BuildRun, None),
            "test" if invocation.command != "exec" || invocation.uses_slot_test_target() => {
                (Class::Test, None)
            }
            "check" | "clippy" if invocation.command != "exec" => (Class::CheckClippy, None),
            "nextest" if invocation.uses_slot_test_target() => (
                Class::Test,
                Some(crate::incremental::nextest_cargo_profile(args).ok()?),
            ),
            _ => return None,
        };
        let cwd = std::env::current_dir().ok()?;
        let manifest = match cli::manifest_path(args) {
            Some(path) => cwd.join(path),
            None => cwd
                .ancestors()
                .map(|dir| dir.join("Cargo.toml"))
                .find(|path| path.is_file())?,
        };
        let manifest = manifest.canonicalize().ok()?;
        let mut graph = Self {
            class,
            packages: Vec::new(),
            manifest: manifest.strip_prefix(checkout).ok()?.to_str()?.to_owned(),
            workspace: false,
            exclude: Vec::new(),
            features: Vec::new(),
            all_features: false,
            no_default_features: false,
            targets: cargo_targets(args, &cwd)?,
            units: Vec::new(),
            recipe: match cargo_profile {
                Some(profile) if profile != "test" => format!("{recipe}:cargo-profile={profile}"),
                _ => recipe.to_owned(),
            },
        };
        graph.read_selections(&args[1..])?;
        Some(graph)
    }

    fn read_selections(&mut self, args: &[OsString]) -> Option<()> {
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            let Some(text) = arg.to_str() else { continue };
            if text == "--" {
                break;
            }
            let (flag, attached) = option(text);
            match flag {
                "--workspace" | "--all" => self.workspace = true,
                "--all-features" => self.all_features = true,
                "--no-default-features" => self.no_default_features = true,
                "-p" | "--package" | "--exclude" | "-F" | "--features" | "--bin" | "--example"
                | "--test" | "--bench" => {
                    let value = attached.or_else(|| args.next()?.to_str())?;
                    match flag {
                        "-p" | "--package" => self.packages.push(value.to_owned()),
                        "--exclude" => self.exclude.push(value.to_owned()),
                        "-F" | "--features" => self.features.extend(
                            value
                                .split(|ch: char| ch == ',' || ch.is_whitespace())
                                .filter(|name| !name.is_empty())
                                .map(str::to_owned),
                        ),
                        _ => self.units.push(format!("{flag}={value}")),
                    }
                }
                "--lib" | "--bins" | "--examples" | "--tests" | "--benches" | "--all-targets"
                | "--doc" | "--no-run" => self.units.push(flag.to_owned()),
                "-m" | "--manifest-path" | "--target" | "--config" | "--message-format"
                | "--profile" | "--cargo-profile" | "-Z" | "--jobs" | "-j" | "-E"
                | "--filter-expr" | "--lockfile-path"
                    if attached.is_none() =>
                {
                    args.next()?;
                }
                _ => {}
            }
        }
        for values in [
            &mut self.packages,
            &mut self.exclude,
            &mut self.features,
            &mut self.targets,
            &mut self.units,
        ] {
            values.sort_unstable();
            values.dedup();
        }
        Some(())
    }

    pub(crate) fn fingerprint(&self) -> String {
        identity::digest(&serde_json::to_string(self).expect("graph consists of strings and flags"))
    }

    /// A test can borrow a plain build's dependency units. The compatibility
    /// key independently excludes builds that compile checkout-target tests.
    pub(crate) fn can_borrow_from(&self, built: &Self) -> bool {
        self.class == Class::Test
            && built.class == Class::BuildRun
            && self.packages == built.packages
            && self.workspace == built.workspace
            && self.exclude == built.exclude
            && self.same_manifest_and_features(built)
            && self.targets == built.targets
            && self.recipe == built.recipe
    }

    pub(crate) fn same_manifest_and_features(&self, other: &Self) -> bool {
        self.manifest == other.manifest
            && self.features == other.features
            && self.all_features == other.all_features
            && self.no_default_features == other.no_default_features
    }
}

fn option(text: &str) -> (&str, Option<&str>) {
    if let Some(short) = text.strip_prefix('-').filter(|rest| !rest.starts_with('-')) {
        let short = short.trim_start_matches(['q', 'v']);
        for (letter, flag) in [
            ('p', "-p"),
            ('F', "-F"),
            ('m', "-m"),
            ('j', "-j"),
            ('Z', "-Z"),
            ('E', "-E"),
        ] {
            if let Some(value) = short.strip_prefix(letter) {
                let value = value.strip_prefix('=').unwrap_or(value);
                return (flag, (!value.is_empty()).then_some(value));
            }
        }
    }
    text.split_once('=')
        .map_or((text, None), |(flag, value)| (flag, Some(value)))
}

/// An empty target list means Cargo builds at the host level of target/, as
/// opposed to an explicit host triple which uses its own subdirectory.
pub(crate) fn cargo_targets(args: &[OsString], cwd: &Path) -> Option<Vec<String>> {
    let targets = cli::flag_values(args, "--target");
    if !targets.is_empty() {
        return targets
            .into_iter()
            .map(|value| target(&value, cwd))
            .collect();
    }
    let environment = std::env::var_os("CARGO_BUILD_TARGET");
    let environment = match environment {
        Some(value) => Some(value.into_string().ok()?),
        None => None,
    };
    configured_targets(
        args,
        cwd,
        &cargo_home::resolve().ok()?,
        environment.as_deref(),
    )
}

fn configured_targets(
    args: &[OsString],
    cwd: &Path,
    home: &Path,
    environment: Option<&str>,
) -> Option<Vec<String>> {
    use serde_json::Value;

    let mut layers = Vec::new();
    for file in wrapper::config_files(cwd, home).ok()?.into_iter().rev() {
        let base = file.parent()?.parent()?.to_path_buf();
        layers.push((cargo_home::read_config(&file).ok()?, base, false));
    }
    for value in wrapper::config_values(args).ok()? {
        layers.push((toml::from_str(&value).ok()?, cwd.to_path_buf(), true));
    }
    let mut settings = Vec::new();
    for (layer, base, cli) in &layers {
        if layer.get("include").is_some() {
            return None;
        }
        if let Some(value) = layer.pointer("/build/target") {
            settings.push((value, base.as_path(), *cli));
        }
    }

    // Cargo prefers CLI config to environment to file config for a scalar,
    // but appends the environment list to array settings.
    match settings.last().copied() {
        Some((Value::String(value), base, cli)) if cli || environment.is_none() => {
            Some(vec![target(value, base)?])
        }
        Some((Value::Array(_), base, _)) => {
            let mut values = Vec::new();
            for (setting, _, _) in &settings {
                for entry in setting.as_array()? {
                    values.push(entry.as_str()?);
                }
            }
            values.extend(environment.into_iter().flat_map(str::split_whitespace));
            if settings.iter().any(|(_, source, _)| *source != base)
                && values.iter().any(|value| {
                    let path = Path::new(value);
                    path.is_relative() && path.extension().is_some_and(|ext| ext == "json")
                })
            {
                // Don't attribute a relative target spec to the wrong config
                // root when several sources contribute to the array.
                return None;
            }
            values
                .into_iter()
                .map(|value| target(value, base))
                .collect()
        }
        Some((Value::String(_), _, _)) | None => environment
            .into_iter()
            .map(|value| target(value, cwd))
            .collect(),
        _ => None,
    }
}

fn target(value: &str, base: &Path) -> Option<String> {
    let value = value.trim();
    if Path::new(value)
        .extension()
        .is_some_and(|ext| ext == "json")
    {
        let path: PathBuf = base.join(value).canonicalize().ok()?;
        return path.to_str().map(str::to_owned);
    }
    Some(value.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_config_uses_cargo_scalar_precedence_and_merges_lists() {
        let fixture = crate::test_fixture::TempDir::new("graph-target-config").unwrap();
        let cwd = fixture.path();
        let config_dir = cwd.join(".cargo");
        let config = config_dir.join("config.toml");
        std::fs::create_dir(&config_dir).unwrap();
        std::fs::write(&config, "build.target = 'from-file'").unwrap();
        let cli = [OsString::from("--config=build.target='from-cli'")];
        assert_eq!(
            configured_targets(&cli, cwd, &config_dir, Some("from-env")),
            Some(vec!["from-cli".to_owned()])
        );
        assert_eq!(
            configured_targets(&[], cwd, &config_dir, Some("from-env")),
            Some(vec!["from-env".to_owned()])
        );

        std::fs::write(&config, "build.target = ['from-file']").unwrap();
        let cli = [OsString::from("--config=build.target=['from-cli']")];
        assert_eq!(
            configured_targets(&cli, cwd, &config_dir, Some("env-one env-two")),
            Some(
                ["from-file", "from-cli", "env-one", "env-two"]
                    .map(str::to_owned)
                    .to_vec()
            )
        );
    }
}
