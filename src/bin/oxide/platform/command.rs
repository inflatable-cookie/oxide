//! The command a machine runs: Oxide's local Cargo command with its recipe as
//! `--config` values, an explicit environment allowlist and no local paths.
//!
//! The machine starts it at the root of its own checkout and places build
//! output itself.

use super::paths::{self, Kind};
use crate::cli::{self, Invocation, Profile};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// The only caller variables sent, besides `CARGO_PROFILE_*`.
const ALLOWED: [&str; 11] = [
    "CARGO_BUILD_TARGET",
    "CARGO_ENCODED_RUSTFLAGS",
    "CARGO_INCREMENTAL",
    "CARGO_TERM_COLOR",
    "NEXTEST_PROFILE",
    "RUSTDOCFLAGS",
    "RUSTFLAGS",
    "RUSTUP_TOOLCHAIN",
    "RUST_BACKTRACE",
    "RUST_LIB_BACKTRACE",
    "RUST_TEST_THREADS",
];
const PROFILE_PREFIX: &str = "CARGO_PROFILE_";
const TARGET_VARIABLE: &str = "CARGO_BUILD_TARGET";
const TOOLCHAIN_VARIABLE: &str = "RUSTUP_TOOLCHAIN";
/// Files that pin a checkout's toolchain. Rustup reads them from the working
/// directory up, and a remote run starts at the root.
const TOOLCHAIN_FILES: [&str; 2] = ["rust-toolchain.toml", "rust-toolchain"];

/// What the caller's side knows.
pub(super) struct Caller<'a> {
    /// The canonical checkout root.
    pub(super) root: &'a Path,
    /// The canonical working directory.
    pub(super) cwd: &'a Path,
    pub(super) environment: &'a [(OsString, OsString)],
    /// Oxide's rustc-wrapper policy bypasses inherited wrappers.
    pub(super) bypass_wrapper: bool,
    /// `rustc --version` as the local command resolves it, if it can be read.
    pub(super) rustc_version: Option<String>,
}

#[derive(Debug, Eq, PartialEq)]
pub(super) struct RemoteCommand {
    pub(super) argv: Vec<String>,
    pub(super) env: BTreeMap<String, String>,
    /// Why the machine was not told a toolchain. Printed once per run.
    pub(super) note: Option<String>,
}

pub(super) fn build(invocation: &Invocation, caller: &Caller<'_>) -> Result<RemoteCommand, String> {
    let nested = caller.cwd.strip_prefix(caller.root).map_err(|_| {
        "--platform runs from inside the checkout it verifies; change into it first".to_owned()
    })?;
    refuse_directory_settings(caller.root, nested)?;
    let args = invocation
        .cargo_args
        .iter()
        .map(|argument| {
            argument
                .to_str()
                .map(str::to_owned)
                .ok_or_else(|| "--platform needs UTF-8 arguments".to_owned())
        })
        .collect::<Result<Vec<_>, _>>()?;
    let separator = args
        .iter()
        .position(|argument| argument == "--")
        .unwrap_or(args.len());
    let (options, trailing) = args.split_at(separator);
    if invocation.command == "clippy" && options.iter().any(|argument| argument == "--fix") {
        return Err(
            "--platform cannot take clippy --fix: the fixes would stay on the machine".to_owned(),
        );
    }
    if invocation.command == "nextest"
        && options.iter().any(|argument| {
            argument.starts_with("-R") || argument == "--rerun" || argument.starts_with("--rerun=")
        })
    {
        return Err(
            "--platform cannot take nextest --rerun: its recorded runs are on this host".to_owned(),
        );
    }

    let mut argv = vec!["cargo".to_owned()];
    let manifest_given = options_for_machine(
        &invocation.command,
        options,
        caller,
        !nested.as_os_str().is_empty(),
        &mut argv,
    )?;
    // Cargo picks the package from the working directory; the machine starts
    // at the root, so name the same manifest.
    if !manifest_given && !nested.as_os_str().is_empty() {
        let manifest = nearest_manifest(caller.root, caller.cwd)
            .ok_or("no Cargo.toml between this directory and the checkout root")?;
        if manifest.parent() != Some(caller.root) {
            let manifest = manifest
                .to_str()
                .ok_or("--platform needs a UTF-8 manifest path")?;
            argv.push("--manifest-path".to_owned());
            argv.push(paths::rebase(
                caller.root,
                caller.cwd,
                "--manifest-path",
                manifest,
            )?);
        }
    }

    let mut config = invocation.profile.config_recipe().to_vec();
    if args
        .iter()
        .any(|argument| argument.contains("oxide-quick") || argument.contains("oxide-debug"))
    {
        config.extend(cli::LEGACY_PROFILE_CONFIG);
    }
    if invocation.no_dep_debug {
        config.push(cli::NO_DEP_DEBUG_CONFIG);
    }
    for value in config {
        argv.push("--config".to_owned());
        argv.push(value.to_owned());
    }
    for argument in trailing {
        refuse_local_path("argument", argument, argument)?;
        argv.push(argument.clone());
    }

    let mut env = environment(invocation.profile, caller)?;
    let note = unpinned_toolchain(&mut env, caller);
    Ok(RemoteCommand { argv, env, note })
}

/// A checkout that pins no toolchain, and a caller that names none, gets the
/// local release as `RUSTUP_TOOLCHAIN`, so the machine compiles with the same
/// Rust. Returns the note when no release can be named.
fn unpinned_toolchain(env: &mut BTreeMap<String, String>, caller: &Caller<'_>) -> Option<String> {
    let named = env
        .get(TOOLCHAIN_VARIABLE)
        .is_some_and(|value| !value.is_empty());
    if named
        || TOOLCHAIN_FILES
            .iter()
            .any(|file| caller.root.join(file).exists())
    {
        return None;
    }
    let Some(line) = caller.rustc_version.as_deref() else {
        return Some(
            "--platform sent no RUSTUP_TOOLCHAIN: the local rustc version cannot be read, so the machine's default applies"
                .to_owned(),
        );
    };
    match release(line) {
        Some(version) => {
            env.insert(TOOLCHAIN_VARIABLE.to_owned(), version.to_owned());
            None
        }
        None => Some(format!(
            "--platform sent no RUSTUP_TOOLCHAIN: the local toolchain {} cannot be named on the machine, so its default applies",
            crate::config::bounded(line)
        )),
    }
}

/// The release in `rustc --version` output (`rustc 1.100.0 (hash date)`).
/// Nightly, beta and other pre-release builds have none that another machine
/// can name, so they return `None`.
fn release(line: &str) -> Option<&str> {
    let mut words = line.split_whitespace();
    if words.next()? != "rustc" {
        return None;
    }
    let version = words.next()?;
    let parts: Vec<&str> = version.split('.').collect();
    let plain = parts.len() == 3
        && parts
            .iter()
            .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()));
    plain.then_some(version)
}

/// Add Cargo's options as the machine must read them, and report whether they
/// name a manifest.
fn options_for_machine(
    command: &str,
    options: &[String],
    caller: &Caller<'_>,
    below_root: bool,
    argv: &mut Vec<String>,
) -> Result<bool, String> {
    let mut manifest_given = false;
    let mut options = options.iter();
    while let Some(argument) = options.next() {
        let Some((kind, flag, written)) = paths::option(command, argument) else {
            refuse_local_path("argument", argument, argument)?;
            argv.push(argument.clone());
            continue;
        };
        let value = match written {
            Some(value) => value,
            None => options
                .next()
                .ok_or_else(|| format!("{flag} requires a value"))?,
        };
        match kind {
            Kind::Manifest | Kind::Path => {
                let flag = if kind == Kind::Manifest {
                    manifest_given = true;
                    "--manifest-path"
                } else {
                    flag
                };
                argv.push(flag.to_owned());
                argv.push(paths::rebase(caller.root, caller.cwd, flag, value)?);
            }
            Kind::Target if paths::is_target_path(value) => {
                argv.push(flag.to_owned());
                argv.push(paths::rebase(caller.root, caller.cwd, flag, value)?);
            }
            Kind::Target | Kind::Config | Kind::Filterset => {
                if kind != Kind::Filterset {
                    refuse_local_path("argument", value, value)?;
                }
                if kind == Kind::Config && below_root && !paths::config_travels_from_below(value) {
                    return Err(format!(
                        "--platform cannot take --config {} from below the checkout root: it may name a path relative to this directory; run from the root",
                        crate::config::bounded(value)
                    ));
                }
                argv.push(argument.clone());
                if written.is_none() {
                    argv.push(value.to_owned());
                }
            }
        }
    }
    Ok(manifest_given)
}

fn environment(profile: Profile, caller: &Caller<'_>) -> Result<BTreeMap<String, String>, String> {
    // Oxide's recipe travels as `--config`, so the caller's copy of a variable
    // it sets or clears locally stays here.
    let owned = |name: &str| {
        profile
            .dev_recipe()
            .iter()
            .map(|(name, _)| *name)
            .chain(
                cli::LEGACY_PROFILE_ENVIRONMENT
                    .iter()
                    .map(|(name, _)| *name),
            )
            .any(|owned| owned == name)
    };
    let mut env = BTreeMap::new();
    for (name, value) in caller.environment {
        let Some(name) = name.to_str() else {
            continue;
        };
        if !(ALLOWED.contains(&name) || name.starts_with(PROFILE_PREFIX)) || owned(name) {
            continue;
        }
        let value = value
            .to_str()
            .ok_or_else(|| format!("--platform needs a UTF-8 value in {name}"))?;
        let value = if name == TARGET_VARIABLE && paths::is_target_path(value) {
            paths::rebase(caller.root, caller.cwd, name, value)?
        } else {
            refuse_local_path("variable", name, value)?;
            value.to_owned()
        };
        env.insert(name.to_owned(), value);
    }
    if caller.bypass_wrapper {
        env.insert("RUSTC_WRAPPER".to_owned(), String::new());
    }
    Ok(env)
}

fn refuse_local_path(what: &str, name: &str, value: &str) -> Result<(), String> {
    if paths::names_local_path(value) {
        return Err(format!(
            "--platform cannot send the local path in {what} {}; use a path relative to the checkout",
            crate::config::bounded(name)
        ));
    }
    Ok(())
}

fn nearest_manifest(root: &Path, cwd: &Path) -> Option<PathBuf> {
    cwd.ancestors()
        .take_while(|directory| directory.starts_with(root))
        .map(|directory| directory.join("Cargo.toml"))
        .find(|manifest| manifest.is_file())
}

/// Cargo and rustup read these from the working directory up. Below the root
/// the machine would not see them, so the run refuses instead of differing.
fn refuse_directory_settings(root: &Path, nested: &Path) -> Result<(), String> {
    for relative in nested.ancestors() {
        if relative.as_os_str().is_empty() {
            break;
        }
        for name in [
            ".cargo/config.toml",
            ".cargo/config",
            "rust-toolchain.toml",
            "rust-toolchain",
        ] {
            let path = relative.join(name);
            if root.join(&path).exists() {
                return Err(format!(
                    "--platform runs start at the checkout root, so {} would not apply; run from the root if it is not needed",
                    path.display()
                ));
            }
        }
    }
    Ok(())
}
