//! The command a machine runs: Oxide's local Cargo command with its recipe as
//! `--config` values, an explicit environment allowlist and no local paths.
//!
//! The machine starts it at the root of its own checkout and places build
//! output itself.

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
/// Prefixes that only mean something on the machine that asked.
const LOCAL_PREFIXES: [&str; 4] = ["/Users/", "/Volumes/", "/private/", "/var/folders/"];
/// Variables that name this machine's own directories.
const LOCAL_VARIABLES: [&str; 3] = ["HOME", "CARGO_HOME", "TMPDIR"];

/// What the caller's side knows.
pub(super) struct Caller<'a> {
    /// The canonical checkout root.
    pub(super) root: &'a Path,
    /// The canonical working directory.
    pub(super) cwd: &'a Path,
    pub(super) environment: &'a [(OsString, OsString)],
    /// Oxide's rustc-wrapper policy bypasses inherited wrappers.
    pub(super) bypass_wrapper: bool,
}

#[derive(Debug, Eq, PartialEq)]
pub(super) struct RemoteCommand {
    pub(super) argv: Vec<String>,
    pub(super) env: BTreeMap<String, String>,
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

    let mut argv = vec!["cargo".to_owned()];
    let mut manifest_given = false;
    let mut options = options.iter();
    while let Some(argument) = options.next() {
        let manifest = if argument == "--manifest-path" {
            Some(
                options
                    .next()
                    .ok_or("--manifest-path requires a value")?
                    .as_str(),
            )
        } else {
            argument.strip_prefix("--manifest-path=")
        };
        match manifest {
            Some(path) => {
                manifest_given = true;
                argv.push("--manifest-path".to_owned());
                argv.push(in_checkout(caller, Path::new(path))?);
            }
            None => argv.push(argument.clone()),
        }
    }
    // Cargo picks the package from the working directory; the machine starts
    // at the root, so name the same manifest.
    if !manifest_given && !nested.as_os_str().is_empty() {
        let manifest = nearest_manifest(caller.root, caller.cwd)
            .ok_or("no Cargo.toml between this directory and the checkout root")?;
        if manifest.parent() != Some(caller.root) {
            argv.push("--manifest-path".to_owned());
            argv.push(in_checkout(caller, &manifest)?);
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
    argv.extend_from_slice(trailing);

    let env = environment(invocation.profile, caller)?;
    let local = local_markers(caller);
    for argument in &argv {
        refuse_local_path("argument", argument, argument, &local)?;
    }
    for (name, value) in &env {
        refuse_local_path("variable", name, value, &local)?;
    }
    Ok(RemoteCommand { argv, env })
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
        env.insert(name.to_owned(), value.to_owned());
    }
    if caller.bypass_wrapper {
        env.insert("RUSTC_WRAPPER".to_owned(), String::new());
    }
    Ok(env)
}

fn local_markers(caller: &Caller<'_>) -> Vec<String> {
    let mut markers: Vec<String> = LOCAL_PREFIXES.map(str::to_owned).to_vec();
    let directories = caller
        .environment
        .iter()
        .filter(|(name, _)| LOCAL_VARIABLES.iter().any(|local| name == local))
        .map(|(_, value)| PathBuf::from(value))
        .chain([caller.root.to_path_buf()]);
    for directory in directories {
        let text = directory.to_string_lossy().trim_end_matches('/').to_owned();
        // `/` and `/tmp` name something on every machine.
        if directory.is_absolute() && !text.is_empty() && text != "/tmp" {
            markers.push(text);
        }
    }
    markers
}

fn refuse_local_path(what: &str, name: &str, value: &str, local: &[String]) -> Result<(), String> {
    if local.iter().any(|marker| value.contains(marker.as_str())) {
        return Err(format!(
            "--platform cannot send the local path in {what} {}; use a path relative to the checkout",
            crate::config::bounded(name)
        ));
    }
    Ok(())
}

/// A path inside the checkout, relative to its root.
fn in_checkout(caller: &Caller<'_>, path: &Path) -> Result<String, String> {
    let resolved =
        caller.cwd.join(path).canonicalize().map_err(|error| {
            format!("cannot resolve --manifest-path {}: {error}", path.display())
        })?;
    resolved
        .strip_prefix(caller.root)
        .ok()
        .and_then(Path::to_str)
        .map(str::to_owned)
        .ok_or_else(|| {
            format!(
                "--platform needs a manifest inside the checkout; {} is not",
                path.display()
            )
        })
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
