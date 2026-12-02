//! The command a machine runs: Oxide's local Cargo command with its recipe as
//! `--config` values, an explicit environment allowlist and no local paths.
//!
//! The machine starts it at the root of its own checkout and places build
//! output itself.

use super::paths::{self, Kind};
use super::source;
use crate::cli::{self, Invocation, Profile};
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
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

/// A wrapped verification command. The original exec argv stays available for
/// host placement. The machine gets Cargo's subcommand and any rustup selector.
#[derive(Debug)]
pub(super) struct ExecCargo {
    subcommand: usize,
    toolchain: Option<String>,
}

impl ExecCargo {
    pub(super) fn parse(
        tool: &[OsString],
        variable: &impl Fn(&str) -> Option<OsString>,
    ) -> Option<Self> {
        let (program, args) = tool.split_first()?;
        let explicit = args.first()?.to_str()?.strip_prefix('+');
        let (subcommand, toolchain) = match (program == "cargo", explicit) {
            (true, None) => (1, None),
            (true, Some(name)) if !name.is_empty() && name.bytes().all(toolchain_character) => {
                (2, Some(format!("+{name}")))
            }
            (false, None) => (
                1,
                Some(format!("+{}", installed_toolchain(program, variable)?)),
            ),
            // The toolchain binary itself does not interpret `+toolchain`.
            _ => return None,
        };
        let args = tool.get(subcommand..)?;
        match args.first()?.to_str()? {
            "check" | "clippy" | "test" => (),
            "nextest" if args.get(1).is_some_and(|arg| arg == "run") => (),
            _ => return None,
        }
        Some(Self {
            subcommand,
            toolchain,
        })
    }

    fn args<'a>(&self, invocation: &'a Invocation) -> &'a [OsString] {
        &invocation.tool[self.subcommand..]
    }
}

fn toolchain_character(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.')
}

/// Recognize a rustup distribution's Cargo, preserving its channel or version
/// while letting rustup on the machine fill in that machine's host triple.
fn installed_toolchain(
    program: &OsStr,
    variable: &impl Fn(&str) -> Option<OsString>,
) -> Option<String> {
    let program = Path::new(program);
    if program.file_name()? != "cargo" {
        return None;
    }
    let toolchains = variable("RUSTUP_HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .or_else(|| variable("HOME").map(|home| PathBuf::from(home).join(".rustup")))?
        .join("toolchains")
        .canonicalize()
        .ok()?;
    let program = program.canonicalize().ok()?;
    let path = program.strip_prefix(toolchains).ok()?;
    let mut parts = path.iter();
    let toolchain = parts.next()?.to_str()?;
    if !parts.eq(["bin", "cargo"].map(OsStr::new)) || !program.is_file() {
        return None;
    }
    let (distribution, arch) = toolchain
        .strip_suffix("-apple-darwin")
        .or_else(|| toolchain.strip_suffix("-unknown-linux-gnu"))
        .or_else(|| toolchain.strip_suffix("-unknown-linux-musl"))?
        .rsplit_once('-')?;
    if !matches!(arch, "aarch64" | "x86_64" | "i686") {
        return None;
    }
    let portable = match distribution.split_once('-') {
        Some(("stable" | "beta" | "nightly", date)) => {
            let parts: Vec<_> = date.split('-').map(str::as_bytes).collect();
            matches!(parts.as_slice(), [year, month, day]
                if [year.len(), month.len(), day.len()] == [4, 2, 2]
                && parts.iter().all(|part| part.iter().all(u8::is_ascii_digit)))
        }
        Some(_) => false,
        None => {
            matches!(distribution, "stable" | "beta" | "nightly")
                || (distribution.split('.').count() == 3
                    && distribution.split('.').all(|part| {
                        !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit())
                    }))
        }
    };
    portable.then(|| distribution.to_owned())
}

/// Cargo arguments and workspace selection shared by the two entry points.
pub(super) fn manifest(invocation: &Invocation, exec: Option<&ExecCargo>) -> Option<PathBuf> {
    let (name, args) = cargo(invocation, exec);
    let manifest = match exec {
        Some(_) => cli::flag_value_os(args, "--manifest-path").map(PathBuf::from),
        None => invocation.manifest_path.clone(),
    };
    manifest.or_else(|| paths::short_manifest(name, args))
}

fn cargo<'a>(invocation: &'a Invocation, exec: Option<&ExecCargo>) -> (&'a str, &'a [OsString]) {
    match exec {
        Some(exec) => {
            let args = exec.args(invocation);
            let name = args[0]
                .to_str()
                .expect("selected exec Cargo subcommand is UTF-8");
            (name, args)
        }
        None => (&invocation.command, &invocation.cargo_args),
    }
}

/// What the caller's side knows.
pub(super) struct Caller<'a> {
    /// The canonical checkout root.
    pub(super) root: &'a Path,
    /// The canonical working directory.
    pub(super) cwd: &'a Path,
    pub(super) environment: &'a [(OsString, OsString)],
    /// Oxide's rustc-wrapper policy bypasses inherited wrappers.
    pub(super) bypass_wrapper: bool,
    /// The local release, read only when the checkout pins none and the caller
    /// names none. An error says why no release can be named.
    pub(super) release: &'a dyn Fn() -> Result<String, String>,
    /// The uploaded tree, which decides which lockfile applies.
    pub(super) uploaded: &'a source::Tree<'a>,
}

#[derive(Debug, Eq, PartialEq)]
pub(super) struct RemoteCommand {
    /// The command phase's Cargo argv, before its launcher.
    pub(super) argv: Vec<String>,
    /// The prepare phase's Cargo argv, before its launcher.
    pub(super) prepare: Vec<String>,
    pub(super) env: BTreeMap<String, String>,
    /// Why the machine was not told a toolchain. Printed once per run.
    pub(super) note: Option<String>,
}

/// The two phases of a remote run. Both start in the checkout root.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Phase {
    Prepare,
    Command,
}

/// Wrap a phase's Cargo argv in a launcher that exports Barge's places as
/// Cargo's variables. The request's `env` map holds literal values only, so
/// `sh` expands the paths on the machine. Only the command runs offline: the
/// prepare phase is the one that fetches.
pub(super) fn launch(phase: Phase, argv: &[String]) -> Vec<String> {
    let offline = match phase {
        Phase::Prepare => "",
        Phase::Command => " CARGO_NET_OFFLINE=true",
    };
    let script = format!(
        "export CARGO_TARGET_DIR=\"$BARGE_CACHE_DIR/target\" CARGO_HOME=\"$BARGE_SHARED_CACHE_DIR/cargo\" CARGO_NET_GIT_FETCH_WITH_CLI=true{offline}; exec \"$@\""
    );
    ["sh", "-c", script.as_str(), "sh"]
        .into_iter()
        .map(str::to_owned)
        .chain(argv.iter().cloned())
        .collect()
}

pub(super) fn build(
    invocation: &Invocation,
    exec: Option<&ExecCargo>,
    caller: &Caller<'_>,
) -> Result<RemoteCommand, String> {
    let nested = caller.cwd.strip_prefix(caller.root).map_err(|_| {
        "--platform runs from inside the checkout it verifies; change into it first".to_owned()
    })?;
    refuse_directory_settings(caller.root, nested)?;
    let (name, args) = cargo(invocation, exec);
    if exec.is_some() {
        cli::refuse_storage_overrides(args)?;
    }
    let args = args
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
    if name == "clippy" && options.iter().any(|argument| argument == "--fix") {
        return Err(
            "--platform cannot take clippy --fix: the fixes would stay on the machine".to_owned(),
        );
    }
    if name == "nextest"
        && options.iter().any(|argument| {
            argument.starts_with("-R") || argument == "--rerun" || argument.starts_with("--rerun=")
        })
    {
        return Err(
            "--platform cannot take nextest --rerun: its recorded runs are on this host".to_owned(),
        );
    }

    let selector = exec.and_then(|exec| exec.toolchain.clone());
    let mut argv = vec!["cargo".to_owned()];
    argv.extend(selector.clone());
    let given = options_for_machine(
        name,
        options,
        caller,
        !nested.as_os_str().is_empty(),
        &mut argv,
    )?;
    let mut manifest = given.manifest;
    // Cargo picks the package from the working directory; the machine starts
    // at the root, so name the same manifest.
    if manifest.is_none() && !nested.as_os_str().is_empty() {
        let found = nearest_manifest(caller.root, caller.cwd)
            .ok_or("no Cargo.toml between this directory and the checkout root")?;
        if found.parent() != Some(caller.root) {
            let found = found
                .to_str()
                .ok_or("--platform needs a UTF-8 manifest path")?;
            let rebased = paths::rebase(caller.root, caller.cwd, "--manifest-path", found)?;
            argv.push("--manifest-path".to_owned());
            argv.push(rebased.clone());
            manifest = Some(rebased);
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
    // The prepare phase fetches what this command resolves: the same toolchain
    // selector, manifest and `--config` values (a patch or source replacement
    // changes what is fetched), and the lock Cargo uses for that manifest.
    let selected = manifest.clone().unwrap_or_else(|| "Cargo.toml".to_owned());
    let locked = lock_for(caller.root, caller.uploaded, &selected)?;
    let mut prepare = vec!["cargo".to_owned()];
    prepare.extend(selector);
    prepare.push("fetch".to_owned());
    if locked {
        prepare.push("--locked".to_owned());
    }
    prepare.extend(given.config);
    if let Some(manifest) = manifest {
        prepare.push("--manifest-path".to_owned());
        prepare.push(manifest);
    }

    let note = unpinned_toolchain(&mut env, caller);
    Ok(RemoteCommand {
        argv,
        prepare,
        env,
        note,
    })
}

/// A checkout that pins no toolchain, and a caller that names none, gets the
/// local release as `RUSTUP_TOOLCHAIN`, so the machine compiles with the same
/// Rust. When no release can be named, returns the note that says why.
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
    match (caller.release)() {
        Ok(version) => {
            env.insert(TOOLCHAIN_VARIABLE.to_owned(), version);
            None
        }
        Err(why) => Some(format!(
            "--platform sent no RUSTUP_TOOLCHAIN: {why}; the machine's default applies"
        )),
    }
}

/// What the caller's Cargo options name and that a fetch must also see.
#[derive(Debug, Default)]
struct Given {
    /// The `--manifest-path`, rebased to the checkout root.
    manifest: Option<String>,
    /// The `--config` words, as the command receives them, without any
    /// `net.offline` setting: prepare has network access by design.
    config: Vec<String>,
}

/// Add Cargo's options as the machine must read them, and return what they name
/// that the prepare phase needs.
fn options_for_machine(
    command: &str,
    options: &[String],
    caller: &Caller<'_>,
    below_root: bool,
    argv: &mut Vec<String>,
) -> Result<Given, String> {
    let mut given = Given::default();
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
                    "--manifest-path"
                } else {
                    flag
                };
                let rebased = paths::rebase(caller.root, caller.cwd, flag, value)?;
                argv.push(flag.to_owned());
                if kind == Kind::Manifest {
                    given.manifest = Some(rebased.clone());
                }
                argv.push(rebased);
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
                if kind == Kind::Config && !value.starts_with("net.offline") {
                    given.config.push(argument.clone());
                    if written.is_none() {
                        given.config.push(value.to_owned());
                    }
                }
            }
        }
    }
    Ok(given)
}

/// Whether the lock Cargo reads for the manifest at `manifest` (relative to the
/// root) is in the uploaded tree. Cargo reads it beside the workspace root it
/// selects for that manifest.
fn lock_for(root: &Path, uploaded: &source::Tree<'_>, manifest: &str) -> Result<bool, String> {
    let lock = workspace_dir(root, manifest)?.join("Cargo.lock");
    let lock = lock
        .to_str()
        .ok_or("--platform needs a UTF-8 manifest path")?;
    uploaded.holds(lock)
}

/// The directory, relative to the root, of the workspace Cargo selects for
/// `manifest`. Cargo answers from the checkout's manifests, which stand in for
/// the upload: they differ only in ignored files. Exclusions, membership and an
/// explicit `package.workspace` all come from Cargo's own rules. The command
/// reads nothing else and writes no lock.
fn workspace_dir(root: &Path, manifest: &str) -> Result<PathBuf, String> {
    let mut command = std::process::Command::new("cargo");
    command
        .current_dir(root)
        .args(["locate-project", "--workspace", "--manifest-path", manifest]);
    let output = crate::budget::output(&mut command)
        .map_err(|error| format!("cannot run cargo locate-project: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "cargo cannot place {manifest} in a workspace: {}",
            crate::config::bounded(String::from_utf8_lossy(&output.stderr).trim())
        ));
    }
    let located: serde_json::Value = serde_json::from_slice(&output.stdout)
        .map_err(|error| format!("cargo locate-project answered unreadably: {error}"))?;
    let workspace = located["root"]
        .as_str()
        .and_then(|path| Path::new(path).parent())
        .ok_or("cargo locate-project named no workspace root")?;
    workspace
        .strip_prefix(root)
        .map(Path::to_path_buf)
        .map_err(|_| "cargo's workspace root is outside the checkout".to_owned())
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
