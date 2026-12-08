//! Implicit artifact layouts come from the native target or a forwarded
//! plain triple. Ask for an explicit selection when Cargo config can choose
//! a different layout, including settings only the placed machine sees.

use crate::platform::source::Tree;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::ffi::OsString;
use std::path::Path;

const BUILD_TARGET: &str = "CARGO_BUILD_TARGET";
const CHOOSE: &str = "pass --target explicitly or name the files with --artifact";

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Inferred {
    Native,
    Environment(String),
}

impl Inferred {
    pub(super) fn triple(&self) -> Option<&str> {
        match self {
            Self::Native => None,
            Self::Environment(triple) => Some(triple),
        }
    }

    /// The synced checkout, Cargo home and parent directories are the actual
    /// layers Cargo will read on the machine. A daemon can also set its own
    /// target environment when the caller forwarded none.
    pub(super) fn check_machine(&self) -> Result<(), String> {
        if std::env::var_os(BUILD_TARGET).as_deref() != self.triple().map(std::ffi::OsStr::new) {
            return Err(format!(
                "{BUILD_TARGET} on the machine differs from the planned target; {CHOOSE}"
            ));
        }
        let cwd = std::env::current_dir().map_err(|error| error.to_string())?;
        let home = crate::runner::barge_cargo_home().map_or_else(crate::cargo_home::resolve, Ok)?;
        for path in crate::wrapper::config_files(&cwd, &home)? {
            let config = crate::cargo_home::read_config(&path)?;
            check_config(&config, &path.display().to_string())?;
        }
        Ok(())
    }
}

pub(super) fn for_plan(
    args: &[OsString],
    nested: &Path,
    env: &[(OsString, OsString)],
    uploaded: &Tree<'_>,
) -> Result<Inferred, String> {
    for config in crate::cli::flag_values(args, "--config") {
        check_config(&parse_config(&config, "--config")?, "--config")?;
    }
    for directory in nested.ancestors() {
        // Cargo loads only one file per directory, preferring the legacy
        // extensionless name when both are present.
        for name in [".cargo/config", ".cargo/config.toml"] {
            let path = directory.join(name);
            let source = path.to_str().ok_or("the Cargo config path must be UTF-8")?;
            if let Some(text) = uploaded.text(source)? {
                check_config(&parse_config(&text, source)?, source)?;
                break;
            }
        }
    }
    let Some((_, target)) = env.iter().find(|(name, _)| name == BUILD_TARGET) else {
        return Ok(Inferred::Native);
    };
    let target = target
        .to_str()
        .filter(|target| crate::layout::plain_triple(target) && *target != "host-tuple")
        .ok_or_else(|| format!("cannot infer artifacts from {BUILD_TARGET}; {CHOOSE}"))?;
    Ok(Inferred::Environment(target.to_owned()))
}

fn parse_config(text: &str, source: &str) -> Result<Value, String> {
    toml::from_str(text).map_err(|_| {
        format!("cannot infer artifacts from unparseable Cargo config {source}; {CHOOSE}")
    })
}

fn check_config(config: &Value, source: &str) -> Result<(), String> {
    if config["build"].get("target").is_some() {
        return Err(format!("Cargo config {source} sets build.target; {CHOOSE}"));
    }
    if config.get("include").is_some() {
        return Err(format!(
            "Cargo config {source} includes another layer that may set build.target; {CHOOSE}"
        ));
    }
    Ok(())
}
