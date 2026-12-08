//! The command a machine runs: Oxide invoked inside the Barge slot, an
//! explicit environment allowlist and no local paths.
//!
//! The machine starts both phases in the caller's directory within its
//! checkout; remote in-slot `oxide` owns target/build placement, profile
//! recipes and wrapper/Kache policy.

use super::paths::{self, Kind};
use super::source;
use super::workspace;
use crate::cli::{self, Invocation, Profile};
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fmt;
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
/// directory up to the checkout root.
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
    /// The local release, read only when the checkout pins none and the caller
    /// names none. An error says why no release can be named.
    pub(super) release: &'a dyn Fn() -> Result<String, String>,
    /// The uploaded tree, which decides which lockfile applies.
    pub(super) uploaded: &'a source::Tree<'a>,
}

#[derive(Debug, Eq, PartialEq)]
pub(super) struct RemoteCommand {
    /// The command phase's `oxide` argv.
    pub(super) argv: Vec<String>,
    /// The prepare phase's Cargo argv, before its launcher.
    pub(super) prepare: Vec<String>,
    pub(super) env: BTreeMap<String, String>,
    /// Why the machine was not told a toolchain. Printed once per run.
    pub(super) note: Option<String>,
}

#[derive(Debug, Eq, PartialEq)]
pub(super) enum BuildError {
    Refused { reason: String, advice: String },
    Failed(String),
}

impl fmt::Display for BuildError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused { reason, advice } => write!(formatter, "{reason}; {advice}"),
            Self::Failed(error) => formatter.write_str(error),
        }
    }
}

impl From<String> for BuildError {
    fn from(error: String) -> Self {
        Self::Failed(error)
    }
}

const PATH_REFUSAL_ADVICE: &str = "use paths inside the checkout, or run without a platform";

/// The repository root for a caller whose current directory is inside Git's
/// metadata directory. Git commands cannot discover the worktree from there,
/// but Barge can still give the more useful cwd refusal.
pub(super) fn git_metadata_root(cwd: &Path) -> Option<PathBuf> {
    cwd.ancestors()
        .find(|path| path.file_name().is_some_and(|name| name == ".git"))
        .and_then(Path::parent)
        .map(Path::to_path_buf)
}

/// The checkout-relative directory Barge must use for both remote phases.
pub(super) fn working_directory(root: &Path, cwd: &Path) -> Result<Option<String>, BuildError> {
    let nested = cwd.strip_prefix(root).map_err(|_| BuildError::Refused {
        reason: "working directory is outside the checkout".to_owned(),
        advice: "change into the checkout first".to_owned(),
    })?;
    let nested = nested.to_str().ok_or_else(|| BuildError::Refused {
        reason: "working directory is not valid UTF-8".to_owned(),
        advice: "use a UTF-8 path inside the checkout".to_owned(),
    })?;
    let cwd = (!nested.is_empty()).then_some(nested);
    barge::run::validate_cwd(cwd).map_err(|error| BuildError::Refused {
        reason: error.to_string(),
        advice: "choose a working directory inside the checkout and outside .git".to_owned(),
    })
}

/// Wrap the prepare Cargo argv in a launcher that exports Barge's places as
/// Cargo's variables. Barge starts each phase in `RunRequest.cwd`; the
/// request's `env` map holds literal values, so `sh` expands the paths on the
/// machine.
pub(super) fn launch_prepare(argv: &[String]) -> Vec<String> {
    let script = "export CARGO_TARGET_DIR=\"$BARGE_CACHE_DIR/target\" CARGO_HOME=\"$BARGE_SHARED_CACHE_DIR/cargo\" CARGO_NET_GIT_FETCH_WITH_CLI=true; exec \"$@\"";
    ["sh", "-c", script, "sh"]
        .into_iter()
        .map(str::to_owned)
        .chain(argv.iter().cloned())
        .collect()
}

pub(super) fn build(
    invocation: &Invocation,
    exec: Option<&ExecCargo>,
    caller: &Caller<'_>,
) -> Result<RemoteCommand, BuildError> {
    working_directory(caller.root, caller.cwd)?;
    let nested = caller
        .cwd
        .strip_prefix(caller.root)
        .map_err(|_| BuildError::Refused {
            reason: "working directory is outside the checkout".to_owned(),
            advice: "change into the checkout first".to_owned(),
        })?;
    refuse_directory_settings(caller.root, nested, caller.uploaded)?;
    let (name, args) = cargo(invocation, exec);
    if exec.is_some() {
        cli::refuse_storage_overrides(args).map_err(|reason| BuildError::Refused {
            reason,
            advice: "remove the Oxide-only storage option, or run without a platform".to_owned(),
        })?;
    }
    let args = args
        .iter()
        .map(|argument| {
            argument
                .to_str()
                .map(str::to_owned)
                .ok_or_else(|| BuildError::Refused {
                    reason: "platform arguments must be UTF-8".to_owned(),
                    advice: "use UTF-8 arguments, or run without a platform".to_owned(),
                })
        })
        .collect::<Result<Vec<_>, _>>()?;
    let separator = args
        .iter()
        .position(|argument| argument == "--")
        .unwrap_or(args.len());
    let (options, trailing) = args.split_at(separator);
    if name == "clippy" && options.iter().any(|argument| argument == "--fix") {
        return Err(BuildError::Refused {
            reason: "clippy --fix would leave its changes on the machine".to_owned(),
            advice: "run without a platform".to_owned(),
        });
    }
    if name == "nextest"
        && options.iter().any(|argument| {
            argument.starts_with("-R") || argument == "--rerun" || argument.starts_with("--rerun=")
        })
    {
        return Err(BuildError::Refused {
            reason: "nextest --rerun uses run records on this host".to_owned(),
            advice: "run without a platform".to_owned(),
        });
    }

    let selector = exec.and_then(|exec| exec.toolchain.clone());
    let mut cargo_options = Vec::new();
    let given =
        options_for_machine(name, options, caller, &mut cargo_options).map_err(|reason| {
            BuildError::Refused {
                reason,
                advice: PATH_REFUSAL_ADVICE.to_owned(),
            }
        })?;
    let mut command_line = vec!["oxide".to_owned()];
    if exec.is_some() {
        command_line.push("exec".to_owned());
        command_line.push("--profile".to_owned());
        command_line.push(invocation.profile.label().to_owned());
        if let Some(manifest) = &invocation.manifest_path {
            let manifest = manifest.to_str().ok_or_else(|| BuildError::Refused {
                reason: "--manifest-path must be UTF-8".to_owned(),
                advice: PATH_REFUSAL_ADVICE.to_owned(),
            })?;
            let remote = remote_checkout_path(caller.root, caller.cwd, "--manifest-path", manifest)
                .map_err(|reason| BuildError::Refused {
                    reason,
                    advice: PATH_REFUSAL_ADVICE.to_owned(),
                })?;
            command_line.push("--manifest-path".to_owned());
            command_line.push(remote);
        }
        command_line.push("--".to_owned());
        command_line.push("cargo".to_owned());
        command_line.extend(selector.clone());
        command_line.extend(cargo_options);
    } else if cli::classify(name) == cli::Class::Modelled {
        command_line.push(name.to_owned());
        command_line.push("--profile".to_owned());
        command_line.push(invocation.profile.label().to_owned());
        if invocation.no_dep_debug {
            command_line.push(cli::NO_DEP_DEBUG.to_owned());
        }
        if let Some(glibc) = &invocation.glibc {
            command_line.extend([crate::cross::GLIBC.to_owned(), glibc.clone()]);
        }
        command_line.extend(cargo_options.into_iter().skip(1).filter(|argument| {
            !(invocation.profile == Profile::Release && argument == "--release")
        }));
    } else {
        command_line.extend(cargo_options);
        if invocation.no_dep_debug {
            command_line.push(cli::NO_DEP_DEBUG.to_owned());
        }
    }
    let manifest = match given.manifest {
        Some(manifest) => Some(manifest),
        None => nearest_manifest(caller.uploaded, nested)
            .map_err(|reason| BuildError::Refused {
                reason,
                advice: "use a workspace manifest in the uploaded checkout".to_owned(),
            })?
            .map(|path| path.to_string_lossy().into_owned()),
    };
    for argument in trailing {
        refuse_local_path("argument", argument, argument).map_err(|reason| {
            BuildError::Refused {
                reason,
                advice: PATH_REFUSAL_ADVICE.to_owned(),
            }
        })?;
        command_line.push(argument.clone());
    }

    let mut env =
        environment(invocation.profile, caller).map_err(|reason| BuildError::Refused {
            reason,
            advice: PATH_REFUSAL_ADVICE.to_owned(),
        })?;
    // The prepare phase fetches what this command resolves: the same toolchain
    // selector, manifest and `--config` values (a patch or source replacement
    // changes what is fetched), and the lock Cargo uses for that manifest.
    let selected = manifest.clone().unwrap_or_else(|| "Cargo.toml".to_owned());
    let locked = lock_for(caller.uploaded, &selected).map_err(|reason| BuildError::Refused {
        reason,
        advice: "fix the selected workspace manifest or run without a platform".to_owned(),
    })?;
    let mut prepare = vec!["cargo".to_owned()];
    prepare.extend(selector);
    prepare.push("fetch".to_owned());
    if locked {
        prepare.push("--locked".to_owned());
    }
    prepare.extend(given.config);
    if let Some(manifest) = given.prepare_manifest {
        prepare.push("--manifest-path".to_owned());
        prepare.push(manifest);
    }

    let note = unpinned_toolchain(&mut env, caller);
    Ok(RemoteCommand {
        argv: command_line,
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
        || caller
            .cwd
            .ancestors()
            .take_while(|dir| dir.starts_with(caller.root))
            .any(|dir| TOOLCHAIN_FILES.iter().any(|file| dir.join(file).exists()))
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
    prepare_manifest: Option<String>,
}

/// Add Cargo's options as the machine must read them, and return what they name
/// that the prepare phase needs.
fn options_for_machine(
    command: &str,
    options: &[String],
    caller: &Caller<'_>,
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
                let remote = if flag == "--user-config-file" && value == "none" {
                    rebased.clone()
                } else {
                    paths::from_cwd(caller.root, caller.cwd, &rebased)?
                };
                argv.push(flag.to_owned());
                if kind == Kind::Manifest {
                    given.manifest = Some(rebased);
                    given.prepare_manifest = Some(remote.clone());
                }
                argv.push(remote);
            }
            Kind::Target if paths::is_target_path(value) => {
                argv.push(flag.to_owned());
                let rebased = paths::rebase(caller.root, caller.cwd, flag, value)?;
                argv.push(paths::from_cwd(caller.root, caller.cwd, &rebased)?);
            }
            Kind::Target | Kind::Config | Kind::Filterset => {
                if kind != Kind::Filterset {
                    refuse_local_path("argument", value, value)?;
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
fn lock_for(uploaded: &source::Tree<'_>, manifest: &str) -> Result<bool, String> {
    let root = workspace::root_of(uploaded, manifest)?;
    let lock = if root.is_empty() {
        "Cargo.lock".to_owned()
    } else {
        format!("{root}/Cargo.lock")
    };
    uploaded.holds(&lock)
}

fn remote_checkout_path(
    root: &Path,
    cwd: &Path,
    flag: &str,
    value: &str,
) -> Result<String, String> {
    let rebased = paths::rebase(root, cwd, flag, value)?;
    paths::from_cwd(root, cwd, &rebased)
}

fn environment(profile: Profile, caller: &Caller<'_>) -> Result<BTreeMap<String, String>, String> {
    // Remote in-slot `oxide` sets its own profile recipe, so the caller's
    // copy of a variable it sets or clears locally stays here.
    let owned = |name: &str| {
        profile
            .dev_recipe()
            .iter()
            .map(|(name, _)| *name)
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
            remote_checkout_path(caller.root, caller.cwd, name, value)?
        } else {
            refuse_local_path("variable", name, value)?;
            value.to_owned()
        };
        env.insert(name.to_owned(), value);
    }
    Ok(env)
}

fn refuse_local_path(what: &str, name: &str, value: &str) -> Result<(), String> {
    if paths::names_local_path(value) {
        return Err(format!(
            "the local path in {what} {} cannot be sent to a machine",
            crate::config::bounded(name)
        ));
    }
    Ok(())
}

/// The nearest `Cargo.toml` from `nested` up to the root, as the upload holds
/// it, relative to the root.
pub(super) fn nearest_manifest(
    uploaded: &source::Tree<'_>,
    nested: &Path,
) -> Result<Option<PathBuf>, String> {
    for directory in nested.ancestors() {
        let manifest = directory.join("Cargo.toml");
        let name = manifest
            .to_str()
            .ok_or("--platform needs a UTF-8 manifest path")?;
        if uploaded.holds(name)? {
            return Ok(Some(manifest));
        }
    }
    Ok(None)
}

/// A local setting below the root is usable remotely only when it travels in
/// the uploaded tree. The remote command starts in the caller's directory, so
/// settings that are uploaded apply there as usual.
fn refuse_directory_settings(
    root: &Path,
    nested: &Path,
    uploaded: &source::Tree<'_>,
) -> Result<(), BuildError> {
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
                let name = path
                    .to_str()
                    .ok_or_else(|| "--platform needs a UTF-8 nested setting path".to_owned())?;
                if !uploaded.holds(name)? {
                    return Err(BuildError::Refused {
                        reason: format!("nested setting {name} is not in the uploaded checkout"),
                        advice: "run from the root if the setting is not needed".to_owned(),
                    });
                }
            }
        }
    }
    Ok(())
}
