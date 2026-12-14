//! Command classes, Oxide profiles and argument translation.

use crate::{budget, cross};
use std::ffi::{OsStr, OsString};
use std::path::PathBuf;

/// How one `oxide` command reaches Cargo.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Class {
    /// `check`, `test`, `clippy`, `build`, `run`: profile-aware and leased.
    Modelled,
    /// Built-ins that compile plus every unknown or external subcommand.
    Building,
    /// Built-ins that never compile; plain Cargo with no lease.
    Plain,
    /// `clean`: private outputs and slot affinity; never a slot.
    Clean,
    /// `init`: `cargo init` when no manifest exists, then adoption.
    Init,
    /// `new`: `cargo new`, then adoption.
    New,
    /// `status`: Oxide-owned.
    Status,
    /// `pool`: Oxide-owned pool registration; not a Cargo built-in.
    Pool,
    /// `outputs`: Oxide-owned final-output placement; not a Cargo built-in.
    Outputs,
    /// `exec`: a tool that calls Cargo itself, leased; not a Cargo built-in.
    Exec,
    /// `targets`: Oxide-owned cross-target readiness; reads only.
    Targets,
}

pub fn classify(command: &str) -> Class {
    match command {
        "check" | "test" | "clippy" | "build" | "run" => Class::Modelled,
        "clean" => Class::Clean,
        "status" => Class::Status,
        "pool" => Class::Pool,
        "outputs" => Class::Outputs,
        "exec" => Class::Exec,
        "targets" => Class::Targets,
        "init" => Class::Init,
        "new" => Class::New,
        "fmt" | "tree" | "metadata" | "add" | "remove" | "update" | "info" | "search"
        | "install" | "uninstall" | "publish" | "login" | "logout" | "owner" | "yank"
        | "vendor" | "fetch" | "generate-lockfile" | "locate-project" | "pkgid" | "version"
        | "help" | "report" | "config" | "package" | "verify-project" => Class::Plain,
        // Dependency scanners and security tools (oxide#130): they forward to
        // the caller's Cargo unchanged, with no lease, pool setup, adoption or
        // build recipe. An unknown external command is still leased.
        command if is_exact_passthrough(command) => Class::Plain,
        _ => Class::Building,
    }
}

/// Dependency scanners and security tools Oxide forwards unchanged.
pub(crate) fn is_exact_passthrough(command: &str) -> bool {
    matches!(command, "deny" | "audit" | "outdated" | "machete")
}

/// Built-ins that compile and accept Cargo's `--profile`.
fn is_building_builtin(command: &str) -> bool {
    matches!(command, "doc" | "bench" | "rustc" | "rustdoc" | "fix")
}

/// Whether Oxide models this command's profile outputs from the command name.
/// Modelled commands and the building built-ins do; an external or unknown
/// subcommand's output directories are not modelled from its name, so it
/// derives its member set from the checkout's committed receipt instead — the
/// same derivation `oxide exec` uses, because an external subcommand is Cargo
/// running `cargo-<name>` (oxide#164).
pub(crate) fn models_profile_outputs(command: &str) -> bool {
    classify(command) == Class::Modelled || is_building_builtin(command)
}

/// Whether one leased command derives its profile member set from this
/// checkout's committed receipt instead of declaring or classifying one
/// (oxide#160 S1, extended by oxide#164).
///
/// Two commands derive: an `exec` that declares no `--output`, and every
/// external or unknown subcommand, which is Cargo running `cargo-<name>` —
/// exactly what `oxide exec -- cargo <name>` runs, so it gets the same
/// receipt-keyed set, the same slot key and the same refusals. A modelled
/// command, a building built-in, or an `exec` with an explicit declaration
/// keeps its own source of truth.
pub(crate) fn derives_from_receipt(command: &str, declared_outputs: &[String]) -> bool {
    if !declared_outputs.is_empty() {
        return false;
    }
    // Only a leased command can derive: `exec` itself, or an external/unknown
    // subcommand (Cargo's building passthrough that is not one of the building
    // built-ins). Every plain, Oxide-owned and modelled command keeps its own
    // path.
    command == "exec" || (classify(command) == Class::Building && !models_profile_outputs(command))
}

/// Whether Cargo itself reads this leased command's `--config` arguments.
/// An external subcommand receives them as its own.
pub fn reads_config_args(command: &str) -> bool {
    classify(command) == Class::Modelled || is_building_builtin(command)
}

/// The user's intent. Strategies stay `build` in the foundation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Profile {
    Quick,
    Debug,
    Release,
}

impl Profile {
    fn parse(value: &str) -> Result<Self, String> {
        match value {
            "quick" => Ok(Self::Quick),
            "debug" => Ok(Self::Debug),
            "release" => Ok(Self::Release),
            other => Err(format!(
                "--profile {other} is not an Oxide profile; use quick, debug or release"
            )),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Quick => "quick",
            Self::Debug => "debug",
            Self::Release => "release",
        }
    }

    /// The recipe this profile selects, in the slot compatibility key.
    /// `quick` and `debug` share Cargo's `dev` name, so the key names the
    /// recipe. Version 2 tunes Cargo's own `dev` profile through
    /// [`Profile::dev_recipe`]. Older development recipes used bare labels.
    pub fn recipe_key(self) -> &'static str {
        match self {
            Self::Quick => "quick:dev-recipe-2",
            Self::Debug => "debug:dev-recipe-2",
            Self::Release => "release",
        }
    }

    /// Cargo's `dev` settings this profile sets (`Some`) or clears (`None`)
    /// in every leased child's environment. Child Cargo calls, including an
    /// external subcommand's `$CARGO`, inherit them; `test` inherits `dev`.
    /// Clearing keeps an outer `debug` command's build override out of a
    /// nested `quick` one. Release leaves `dev` as the caller has it.
    pub fn dev_recipe(self) -> &'static [(&'static str, Option<&'static str>)] {
        match self {
            Self::Quick => &[
                ("CARGO_PROFILE_DEV_DEBUG", Some("line-tables-only")),
                ("CARGO_PROFILE_DEV_BUILD_OVERRIDE_DEBUG", None),
            ],
            Self::Debug => &[
                ("CARGO_PROFILE_DEV_DEBUG", Some("full")),
                ("CARGO_PROFILE_DEV_BUILD_OVERRIDE_DEBUG", Some("full")),
            ],
            Self::Release => &[],
        }
    }
}

pub(crate) const PLATFORM: &str = "--platform";
pub(crate) const RUN_RESULT: &str = "--run-result";
pub(crate) const ARTIFACT: &str = "--artifact";
pub(crate) const PLATFORM_COMMANDS: &str = "build, check, clippy, test and nextest run";

pub(crate) fn takes_platform(command: &str, cargo_args: &[OsString]) -> bool {
    command == "build" || verifies(command, cargo_args)
}

/// Whether a leased command only verifies, so it may run on another platform
/// and record a run result. Everything else produces artifacts needed here.
/// `cargo_args` start with the Cargo subcommand. A `nextest` invocation
/// verifies only for its `run` subcommand, wherever global options place it
/// (`cargo nextest --manifest-path <path> run …` included: Oxide itself
/// injects that flag for an implicit workspace).
pub(crate) fn verifies(command: &str, cargo_args: &[OsString]) -> bool {
    match command {
        "check" | "clippy" | "test" => true,
        "nextest" => nextest_build_subcommand(cargo_args) == Some("run"),
        _ => false,
    }
}

/// The building subcommand of a `cargo nextest` invocation (`args[0]` is
/// `nextest`): `run`/`r`, `list` or `archive`, which compile test binaries.
/// Global nextest options may precede the subcommand
/// (`cargo nextest --profile ci run …`), so their values are skipped; an
/// unrecognised first positional is not a building subcommand.
pub(crate) fn nextest_build_subcommand(args: &[OsString]) -> Option<&'static str> {
    const GLOBAL_VALUE_FLAGS: &[&str] = &[
        "--color",
        "--manifest-path",
        "--config-file",
        "--user-config-file",
        "--tool-config-file",
        "--profile",
    ];
    let mut iter = args.iter().skip(1);
    while let Some(argument) = iter.next() {
        let text = argument.to_str()?;
        if text == "--" {
            return None;
        }
        if GLOBAL_VALUE_FLAGS.contains(&text) {
            iter.next();
            continue;
        }
        if text.starts_with('-') && !text.starts_with("--") {
            // A short cluster: `-P` is the only global short that takes a
            // value. It ends the cluster (`-P ci`) or carries it (`-Pci`).
            if let Some(position) = text.find('P') {
                if position == text.len() - 1 {
                    iter.next();
                }
            }
            continue;
        }
        if text.starts_with('-') {
            continue;
        }
        return match text {
            "run" | "r" => Some("run"),
            "list" => Some("list"),
            "archive" => Some("archive"),
            _ => None,
        };
    }
    None
}

/// The refusal for Oxide's platform flags on a command that cannot take them.
fn platform_flag_refusal(flag: &str, command: &str) -> String {
    format!(
        "{flag} is for {PLATFORM_COMMANDS}; `oxide {command}` runs here because its output is needed locally"
    )
}

fn external_platform_flag_refusal(flag: &str, command: &str) -> String {
    format!(
        "{flag} is an Oxide option for {PLATFORM_COMMANDS}; external subcommand `{command}` cannot take it"
    )
}

/// An external or unknown subcommand owns its own flags, so only a `--platform`
/// whose value is a platform constraint is Oxide's there (`cargo ndk
/// --platform 21` stays the tool's).
fn tool_platform_value(args: &[OsString]) -> bool {
    flag_values(args, PLATFORM)
        .iter()
        .any(|value| crate::platform::constraint::parse(value).is_ok())
}

/// Refuse a platform request on a command Oxide passes to Cargo without a
/// lease. Cargo takes no `--platform` itself.
pub(crate) fn refuse_unleased_platform(command: &str, args: &[OsString]) -> Result<(), String> {
    if tool_platform_value(args) {
        return Err(platform_flag_refusal(PLATFORM, command));
    }
    Ok(())
}

/// Remove `--flag value` or `--flag=value` before any `--`, returning the
/// value. A repeated or valueless flag is refused.
pub(crate) fn take_value_flag(
    args: &mut Vec<OsString>,
    flag: &str,
) -> Result<Option<OsString>, String> {
    let mut values = take_value_flags(args, flag)?;
    if values.len() > 1 {
        return Err(format!("{flag} may be given only once"));
    }
    Ok(values.pop())
}

pub(crate) fn take_value_flags(
    args: &mut Vec<OsString>,
    flag: &str,
) -> Result<Vec<OsString>, String> {
    use std::os::unix::ffi::OsStrExt;
    let prefix = format!("{flag}=");
    let mut values = Vec::new();
    let mut index = 0;
    while index < args.len() && args[index] != "--" {
        let found = if args[index] == flag {
            // Another option is never the value: `--platform --help` must keep
            // its `--help`.
            let next = args
                .get(index + 1)
                .filter(|next| !next.as_encoded_bytes().starts_with(b"-"))
                .cloned()
                .ok_or_else(|| format!("{flag} requires a value"))?;
            args.drain(index..index + 2);
            next
        } else if let Some(inline) = args[index].as_bytes().strip_prefix(prefix.as_bytes()) {
            let inline = OsStr::from_bytes(inline).to_owned();
            args.remove(index);
            inline
        } else {
            index += 1;
            continue;
        };
        if found.is_empty() {
            return Err(format!("{flag} requires a value"));
        }
        values.push(found);
    }
    Ok(values)
}

fn take_platform(args: &mut Vec<OsString>) -> Result<Option<String>, String> {
    take_value_flag(args, PLATFORM)?
        .map(|value| {
            value
                .into_string()
                .map_err(|_| format!("{PLATFORM} must be valid UTF-8"))
        })
        .transpose()
}

/// A parsed leased command.
#[derive(Debug, Eq, PartialEq)]
pub struct Invocation {
    pub command: String,
    /// Slot profile; building passthrough uses quick unless a built-in names one.
    pub profile: Profile,
    /// Whether the quick Cargo recipe omits dependency debuginfo.
    pub no_dep_debug: bool,
    /// Arguments after `cargo`, excluding the recipe's dependency override.
    pub cargo_args: Vec<OsString>,
    /// `run` only: arguments for the built program.
    pub program_args: Vec<OsString>,
    /// `run` only: the caller asked for JSON messages on stdout.
    pub json_messages: bool,
    pub manifest_path: Option<PathBuf>,
    /// The first `--target` value before `--`, which keys the slot.
    pub target: Option<String>,
    /// Every `--target` value before `--`, in order: each one selects a
    /// profile output member (`<triple>/debug` or `<triple>/release`).
    pub targets: Vec<String>,
    /// Whether the caller selected a recipe explicitly, including via
    /// `--no-dep-debug`. `bench` otherwise uses its release-based profile.
    pub explicit_profile: bool,
    /// `exec` only: every `--output <member>` declaration, in order. The
    /// caller declares the tool's complete profile-output set.
    pub declared_outputs: Vec<String>,
    /// `exec` only: the tool and its arguments, spawned as given.
    pub tool: Vec<OsString>,
    /// Opt-in per-command admission and execution budgets (oxide#140).
    pub budget: budget::Options,
    /// `--platform` as given, on a build or verification command.
    pub platform: Option<String>,
    /// `--run-result` as given, on the same commands.
    pub run_result: Option<PathBuf>,
    /// `build` only: the validated `--glibc` floor, which selects zigbuild.
    pub glibc: Option<String>,
    /// `build --platform` only: explicit workspace-relative output files.
    pub artifacts: Vec<String>,
    /// `run` only: the caller's `-p`/`--package` selection, used to pick a
    /// binary once the budget clock exists.
    pub package: Option<String>,
}

pub(crate) const NO_DEP_DEBUG: &str = "--no-dep-debug";
pub(crate) const NO_DEP_DEBUG_CONFIG: &str = r#"profile.dev.package."*".debug=0"#;
const NO_DEP_DEBUG_QUICK_ONLY: &str = "--no-dep-debug applies only to quick Cargo commands";

impl Invocation {
    /// Use the effective recipe in the slot compatibility key.
    pub fn recipe_key(&self) -> &'static str {
        if self.no_dep_debug {
            "quick:dev-recipe-2:no-dep-debug"
        } else {
            self.profile.recipe_key()
        }
    }

    /// The arguments of a test command whose Cargo invocation is visible.
    pub(crate) fn test_args(&self) -> Option<&[OsString]> {
        let args = self.visible_cargo_args()?;
        let command = args.first()?.to_str()?;
        (command == "test" || (command == "nextest" && verifies(command, args))).then_some(args)
    }

    /// The arguments of a building `nextest` invocation (`run`, `list` or
    /// `archive`) whose Cargo invocation is visible, direct or under `exec`.
    pub(crate) fn nextest_build_args(&self) -> Option<&[OsString]> {
        let args = self.visible_cargo_args()?;
        if args.first().and_then(|arg| arg.to_str()) != Some("nextest") {
            return None;
        }
        nextest_build_subcommand(args)?;
        Some(args)
    }

    /// The visible Cargo arguments: this command's own, or the `cargo`
    /// command `exec` was given (with its optional `+toolchain`).
    pub(crate) fn visible_cargo_args(&self) -> Option<&[OsString]> {
        let args = if self.command == "exec" {
            let (program, args) = self.tool.split_first()?;
            if std::path::Path::new(program).file_name() != Some(OsStr::new("cargo")) {
                return None;
            }
            if let Some(toolchain) = args
                .first()
                .and_then(|arg| arg.to_str())
                .and_then(|arg| arg.strip_prefix('+'))
            {
                if toolchain.is_empty() {
                    return None;
                }
                &args[1..]
            } else {
                args
            }
        } else {
            &self.cargo_args
        };
        Some(args)
    }

    /// Running tests need the same final binaries throughout the lease.
    pub(crate) fn uses_slot_test_target(&self) -> bool {
        self.test_args().is_some_and(|args| {
            self.declared_outputs.is_empty()
                && !args
                    .iter()
                    .take_while(|arg| *arg != "--")
                    .any(|arg| arg == "--no-run")
                && refuse_storage_overrides(args).is_ok()
        })
    }

    /// Whether this command's slot may be shared between local leased tests
    /// and the checkout-target commands that never compile a test unit.
    ///
    /// A checkout-target test unit that uses `env!("CARGO_BIN_EXE_<name>")`
    /// embeds its target-specific path, and its binary is not the copy kept in
    /// `<slot>/test-target` for a leased run. This repository's tests resolve
    /// companion binaries at run time instead of embedding that path in test
    /// code; Kache inputs still determine whether units match across slots.
    /// Leased test binaries stay in `<slot>/test-target`.
    /// Plain `build` and `run` compile no test unit; `check` and `clippy` write
    /// placeholders instead of the path and are never reused by a test.
    /// Anything else (`test --no-run`, `bench`, an `--all-targets` or
    /// `--tests` build, `exec`, an unknown tool) keeps its own slots.
    pub(crate) fn shares_test_slot(&self) -> bool {
        self.uses_slot_test_target()
            || match self.command.as_str() {
                "check" | "clippy" => true,
                "build" | "run" => !selects_test_units(&self.cargo_args),
                _ => false,
            }
    }
}

/// Slot-key facts for a command that [`Invocation::shares_test_slot`].
pub(crate) const SHARED_TEST_SLOT_FACTS: &str = "no-checkout-test-units-v1\n";

/// Whether Cargo arguments before `--` select test or benchmark targets.
fn selects_test_units(args: &[OsString]) -> bool {
    args.iter().take_while(|arg| *arg != "--").any(|arg| {
        let Some(arg) = arg.to_str() else {
            return true;
        };
        matches!(
            arg,
            "--tests" | "--test" | "--benches" | "--bench" | "--all-targets"
        ) || arg.starts_with("--test=")
            || arg.starts_with("--bench=")
    })
}

/// Remove the Oxide flag from Cargo options while preserving all trailing args.
pub(crate) fn take_no_dep_debug(args: &mut Vec<OsString>) -> bool {
    let mut before_separator = true;
    let mut found = false;
    args.retain(|arg| {
        if arg == "--" {
            before_separator = false;
        }
        if before_separator && arg == NO_DEP_DEBUG {
            found = true;
            return false;
        }
        true
    });
    found
}

pub const EXEC_USAGE: &str = "\
USAGE:
    oxide exec [--admission-budget <dur>] [--execution-budget <dur>]
               [--budget-events <fd>] [--manifest-path <Cargo.toml>]
               [--platform <constraint>]
               [--profile quick|debug|release] [--output <member>]...
               -- <command> [args]

A budget is opt-in and independently optional: --admission-budget bounds the
time before the tool starts, --execution-budget the tool's whole group (its
own Cargo included), and both remain in force until the command ends.

Runs one tool that calls Cargo itself (a Tauri CLI, an npm or bun script) for
one Cargo workspace, with Oxide's storage, profile recipe and rustc-wrapper
policy in its environment. The workspace comes from the current directory or
--manifest-path; the tool keeps this working directory and its arguments.
--profile selects the recipe and slot only: the tool still picks its own
dev or release build. --output <member> declares a profile output member
(repeatable, e.g. debug, release, <triple>/debug) in a profile-layout
checkout; without it, the set derives from the checkout's receipt. Final
outputs stay in <workspace>/target (or the placed profile members in
permanent mode). The tool runs as leader of its own process group; the slot
stays held until every process in that group has exited. Its exit code is
returned (128 + signal when a signal ended it). A terminal standard input is
not passed: the tool reads end-of-file. Cooperative only: a tool that sets its
own target or build directory, changes workspace or toolchain, or leaves its
process group with setsid escapes Oxide's storage and closure.

--platform also allows direct cargo check, clippy, test
and nextest run commands to run on a Barge machine. A remote run gets only
the platform environment allowlist. The machine places build and target
directories.
";

/// Parse `oxide exec`. Oxide's options come before the mandatory `--`; the
/// command after it is kept exactly. `Ok(None)` asks for help.
pub fn parse_exec(args: &[OsString]) -> Result<Option<Invocation>, String> {
    let mut args = args.to_vec();
    let platform = take_platform(&mut args)?;
    let (budget, args) = budget::scan(&args)?;
    let args = &args[..];
    let mut profile = None;
    let mut manifest_path = None;
    let mut declared_outputs = Vec::new();
    let mut iter = args.iter();
    let mut tool = None;
    while let Some(argument) = iter.next() {
        let text = argument
            .to_str()
            .ok_or("exec options must be valid UTF-8")?;
        if text == "--" {
            tool = Some(iter.by_ref().cloned().collect::<Vec<_>>());
            break;
        }
        if text == "-h" || text == "--help" {
            return Ok(None);
        }
        if text == NO_DEP_DEBUG {
            return Err(format!(
                "{NO_DEP_DEBUG_QUICK_ONLY}; Cargo has no environment override that oxide exec could pass to the tool"
            ));
        }
        if text == RUN_RESULT || text.starts_with("--run-result=") {
            return Err(platform_flag_refusal(RUN_RESULT, "exec"));
        }
        let mut value = |flag: &str| -> Result<Option<String>, String> {
            if text == flag {
                return iter
                    .next()
                    .and_then(|value| value.to_str())
                    .map(|value| Some(value.to_owned()))
                    .ok_or(format!("{flag} requires a value"));
            }
            Ok(text.strip_prefix(&format!("{flag}=")).map(str::to_owned))
        };
        if let Some(path) = value("--manifest-path")? {
            if path.is_empty() {
                return Err("--manifest-path requires a value".to_owned());
            }
            if manifest_path.replace(PathBuf::from(path)).is_some() {
                return Err("--manifest-path may be given only once".to_owned());
            }
            continue;
        }
        if let Some(name) = value("--profile")? {
            if profile.replace(Profile::parse(&name)?).is_some() {
                return Err("--profile may be given only once".to_owned());
            }
            continue;
        }
        if let Some(name) = value("--output")? {
            // Validate the member form here, before any effect.
            crate::layout::Member::parse(&name)?;
            if declared_outputs.iter().any(|declared| declared == &name) {
                return Err(format!(
                    "--output {name} is given more than once; one declaration is enough"
                ));
            }
            declared_outputs.push(name);
            continue;
        }
        if text == "--release" || text == "-r" {
            return Err("exec takes --profile release, not --release".to_owned());
        }
        refuse_storage_overrides(std::slice::from_ref(argument))?;
        return Err(format!(
            "exec does not take {text}; put the command after `--`: oxide exec -- <command>"
        ));
    }
    let tool = tool.ok_or("exec needs `--` before the command: oxide exec -- <command>")?;
    if tool.first().is_none_or(|program| program.is_empty()) {
        return Err("exec needs a command after `--`".to_owned());
    }
    // The complete declaration is validated as one set: bounded, unique and
    // prefix-free.
    let declared = crate::layout::declared(&declared_outputs)?;
    if declared.members().len() != declared_outputs.len() {
        return Err("two --output declarations name the same member".to_owned());
    }
    Ok(Some(Invocation {
        command: "exec".to_owned(),
        profile: profile.unwrap_or(Profile::Quick),
        no_dep_debug: false,
        cargo_args: Vec::new(),
        program_args: Vec::new(),
        json_messages: false,
        manifest_path,
        target: None,
        targets: Vec::new(),
        explicit_profile: profile.is_some(),
        declared_outputs,
        tool,
        budget,
        package: None,
        platform,
        run_result: None,
        glibc: None,
        artifacts: Vec::new(),
    }))
}

/// Parse a leased command (`Modelled` or `Building`).
pub fn parse_leased(command: &str, args: &[OsString]) -> Result<Invocation, String> {
    let mut args = args.to_vec();
    // Oxide's platform flags come out first, wherever they sit before `--`, so
    // the budget prefix keeps working around them.
    let known = classify(command) == Class::Modelled || is_building_builtin(command);
    let (platform, run_result) = if known || command == "nextest" || tool_platform_value(&args) {
        (
            take_platform(&mut args)?,
            take_value_flag(&mut args, RUN_RESULT)?,
        )
    } else {
        (None, take_value_flag(&mut args, RUN_RESULT)?)
    };
    let run_result = run_result.map(PathBuf::from);
    let artifacts = if command == "build" {
        let artifacts = take_value_flags(&mut args, ARTIFACT)?;
        if !artifacts.is_empty() && platform.is_none() {
            return Err(format!("{ARTIFACT} requires build --platform"));
        }
        artifacts
            .into_iter()
            .map(|value| {
                value
                    .into_string()
                    .map_err(|_| format!("{ARTIFACT} must be valid UTF-8"))
            })
            .collect::<Result<_, _>>()?
    } else {
        Vec::new()
    };
    // An external subcommand owns its own `--glibc`.
    let glibc = if known {
        take_value_flag(&mut args, cross::GLIBC)?
            .map(|value| {
                value
                    .into_string()
                    .map_err(|_| format!("{} must be valid UTF-8", cross::GLIBC))
            })
            .transpose()?
    } else {
        None
    };
    let (budget, mut args) = budget::scan(&args)?;
    let no_dep_debug = take_no_dep_debug(&mut args);
    let args = &args[..];
    refuse_storage_overrides(args)?;
    let package = package_selection(args);
    let manifest_path = manifest_value_os(args).map(PathBuf::from);
    let targets = flag_values(args, "--target");
    let target = targets.first().cloned();
    if let Some(glibc) = &glibc {
        cross::validate(command, glibc, &targets)?;
    }
    let modelled = classify(command) == Class::Modelled;
    if !modelled && !is_building_builtin(command) {
        if no_dep_debug
            && (flag_values(args, "--profile")
                .iter()
                .any(|profile| matches!(profile.as_str(), "debug" | "release"))
                || args
                    .iter()
                    .take_while(|argument| *argument != "--")
                    .any(|argument| argument == "--release" || argument == "-r"))
        {
            return Err(NO_DEP_DEBUG_QUICK_ONLY.to_owned());
        }
        // The external subcommand still owns the remaining arguments.
        let mut cargo_args = vec![OsString::from(command)];
        cargo_args.extend_from_slice(args);
        refuse_artifact_commands(
            command,
            &cargo_args,
            platform.is_some(),
            run_result.is_some(),
        )?;
        return Ok(Invocation {
            command: command.to_owned(),
            profile: Profile::Quick,
            no_dep_debug,
            cargo_args,
            program_args: Vec::new(),
            json_messages: false,
            manifest_path,
            target,
            targets,
            explicit_profile: false,
            declared_outputs: Vec::new(),
            tool: Vec::new(),
            budget,
            package,
            platform,
            run_result,
            glibc,
            artifacts,
        });
    }

    refuse_artifact_commands(
        command,
        &[OsString::from(command)],
        platform.is_some(),
        run_result.is_some(),
    )?;
    let run = command == "run";
    let mut selected = None;
    let mut release = false;
    let mut message_format: Option<String> = None;
    let mut cargo_args = vec![OsString::from(if run { "build" } else { command })];
    let mut program_args = Vec::new();
    let mut iter = args.iter();
    while let Some(argument) = iter.next() {
        let text = argument.to_str().unwrap_or_default();
        if text == "--" {
            if run {
                program_args.extend(iter.by_ref().cloned());
            } else {
                cargo_args.push(argument.clone());
                cargo_args.extend(iter.by_ref().cloned());
            }
            break;
        }
        let profile_value = if text == "--profile" {
            Some(
                iter.next()
                    .and_then(|value| value.to_str())
                    .ok_or("--profile requires quick, debug or release")?,
            )
        } else {
            text.strip_prefix("--profile=")
        };
        if let Some(value) = profile_value {
            if selected.replace(Profile::parse(value)?).is_some() {
                return Err("--profile may be given only once".to_owned());
            }
            continue;
        }
        if text == "--release" || text == "-r" {
            release = true;
            continue;
        }
        if run {
            let format = if text == "--message-format" {
                Some(
                    iter.next()
                        .and_then(|value| value.to_str())
                        .ok_or("--message-format requires a value")?,
                )
            } else {
                text.strip_prefix("--message-format=")
            };
            if let Some(format) = format {
                // `run` reads Cargo's JSON messages to find the program, so it
                // keeps the caller's json variant as given and refuses a human
                // format instead of quietly overriding either choice.
                if !format.starts_with("json") {
                    return Err(format!(
                        "--message-format {format} is refused: oxide run reads Cargo's JSON messages to find the program, so it takes a json variant (json, json-render-diagnostics, json-diagnostic-short or json-diagnostic-rendered-ansi)"
                    ));
                }
                message_format = Some(format.to_owned());
                continue;
            }
        }
        cargo_args.push(argument.clone());
    }
    if release && selected.is_some_and(|profile| profile != Profile::Release) {
        return Err("--release conflicts with --profile quick or debug".to_owned());
    }
    let profile = if release {
        Profile::Release
    } else {
        selected.unwrap_or(Profile::Quick)
    };
    if no_dep_debug && profile != Profile::Quick {
        return Err(NO_DEP_DEBUG_QUICK_ONLY.to_owned());
    }
    let explicit_profile = selected.is_some() || no_dep_debug;
    // Oxide consumes its own `--profile` and never forwards `quick` or
    // `debug` as a Cargo profile name. Even on Cargo 1.99.1 / 1.100.0 where
    // `--profile debug` is accepted into `target/debug/`, Cargo's `debug`
    // profile inherits `dev` without enabling `build-override` debuginfo,
    // bypasses `[profile.test]` on `test --profile debug`, and does not reach
    // `exec` tools invoking `dev`. Keeping the `dev` environment recipe handles
    // Cargo 1.95.0–1.100.0 uniformly (`test` inherits `dev`; `bench` with an
    // explicit quick or debug profile passes `--profile dev`).
    let flags = match profile {
        Profile::Release => vec![OsString::from("--release")],
        Profile::Quick | Profile::Debug if command == "bench" && explicit_profile => {
            vec![OsString::from("--profile"), OsString::from("dev")]
        }
        _ => Vec::new(),
    };
    let position = cargo_args
        .iter()
        .position(|argument| argument == "--")
        .unwrap_or(cargo_args.len());
    cargo_args.splice(position..position, flags);
    if run {
        // Without a caller format, Oxide asks for the rendered diagnostics it
        // otherwise never sees. A caller's json variant keeps its meaning.
        let format = message_format
            .as_deref()
            .unwrap_or("json-render-diagnostics");
        cargo_args.push(OsString::from(format!("--message-format={format}")));
    }
    Ok(Invocation {
        command: command.to_owned(),
        profile,
        no_dep_debug,
        cargo_args,
        program_args,
        json_messages: message_format.is_some(),
        manifest_path,
        target,
        targets,
        explicit_profile,
        declared_outputs: Vec::new(),
        tool: Vec::new(),
        budget,
        package,
        platform,
        run_result,
        glibc,
        artifacts,
    })
}

fn refuse_artifact_commands(
    command: &str,
    cargo_args: &[OsString],
    platform_given: bool,
    run_result_given: bool,
) -> Result<(), String> {
    if takes_platform(command, cargo_args) {
        return Ok(());
    }
    for (flag, given) in [(PLATFORM, platform_given), (RUN_RESULT, run_result_given)] {
        if given {
            if flag == PLATFORM && crate::runner::in_barge_slot_env() {
                continue;
            }
            if flag == PLATFORM
                && classify(command) == Class::Building
                && !is_building_builtin(command)
            {
                return Err(external_platform_flag_refusal(flag, command));
            }
            return Err(platform_flag_refusal(flag, command));
        }
    }
    Ok(())
}

/// Oxide owns storage placement: `--target-dir` and `--config` values that set
/// the build or target directory are refused. A `--config` file path is
/// refused because its contents could do the same.
pub fn refuse_storage_overrides(args: &[OsString]) -> Result<(), String> {
    let mut iter = args.iter();
    while let Some(argument) = iter.next() {
        let text = argument.to_str().unwrap_or_default();
        if text == "--" {
            break;
        }
        if text == "--target-dir" || text.starts_with("--target-dir=") {
            return Err(
                "--target-dir is refused: Oxide places build output (intermediates and final artifacts)"
                    .to_owned(),
            );
        }
        let config = if text == "--config" {
            Some(
                iter.next()
                    .and_then(|value| value.to_str())
                    .ok_or("--config requires a KEY=VALUE or a file path")?,
            )
        } else {
            text.strip_prefix("--config=")
        };
        let Some(config) = config else {
            continue;
        };
        let Some((key, _)) = config.split_once('=') else {
            return Err(format!(
                "--config {config} is refused: a config file could set build.build-dir or build.target-dir, which Oxide owns"
            ));
        };
        let key: String = key
            .chars()
            .filter(|character| !matches!(character, '"' | '\'' | ' ' | '\t'))
            .collect::<String>()
            .replace('_', "-");
        if matches!(
            key.as_str(),
            "build" | "build.build-dir" | "build.target-dir"
        ) {
            return Err(format!(
                "--config {key} is refused: Oxide owns build and target directory placement"
            ));
        }
    }
    Ok(())
}

/// The value of `--flag value` or `--flag=value` before any `--`, as given.
///
/// The scan compares bytes, so one non-UTF-8 argument never hides a later
/// match (a `--manifest-path` may name a path that is not UTF-8 at all).
pub(crate) fn flag_value_os(args: &[OsString], flag: &str) -> Option<OsString> {
    use std::os::unix::ffi::OsStrExt;
    let mut iter = args.iter();
    let prefix = format!("{flag}=");
    let flag = flag.as_bytes();
    while let Some(argument) = iter.next() {
        let bytes = argument.as_os_str().as_bytes();
        if bytes == b"--" {
            return None;
        }
        if bytes == flag {
            return iter.next().cloned();
        }
        if let Some(value) = bytes.strip_prefix(prefix.as_bytes()) {
            return Some(OsStr::from_bytes(value).to_owned());
        }
    }
    None
}

/// The `--manifest-path` value before any `--`, long or Cargo's short `-m`
/// form (`-m <path>`, `-m<path>`, `-m=<path>`, and `-m` after the quiet and
/// verbose switches in one cluster, as `platform::paths` recognizes).
pub(crate) fn manifest_value_os(args: &[OsString]) -> Option<OsString> {
    if let Some(value) = flag_value_os(args, "--manifest-path") {
        return Some(value);
    }
    let mut iter = args.iter();
    while let Some(argument) = iter.next() {
        let Some(text) = argument.to_str() else {
            continue;
        };
        if text == "--" {
            return None;
        }
        let Some(cluster) = text.strip_prefix('-').filter(|rest| !rest.starts_with('-')) else {
            continue;
        };
        let Some(rest) = cluster.trim_start_matches(['q', 'v']).strip_prefix('m') else {
            continue;
        };
        if rest.is_empty() {
            return iter.next().cloned();
        }
        return Some(OsString::from(rest.strip_prefix('=').unwrap_or(rest)));
    }
    None
}

/// [`flag_value_os`] for a flag whose value must be UTF-8.
fn flag_value(args: &[OsString], flag: &str) -> Option<String> {
    flag_value_os(args, flag).and_then(|value| value.into_string().ok())
}

/// Every value of `--flag value` and `--flag=value` before any `--`, in the
/// caller's order. Repeated `--target` values each select a profile output
/// member.
pub(crate) fn flag_values(args: &[OsString], flag: &str) -> Vec<String> {
    let mut values = Vec::new();
    let mut iter = args.iter();
    let prefix = format!("{flag}=");
    while let Some(argument) = iter.next() {
        let Some(text) = argument.to_str() else {
            continue;
        };
        if text == "--" {
            break;
        }
        if text == flag {
            if let Some(value) = iter.next().and_then(|value| value.to_str()) {
                values.push(value.to_owned());
            }
            continue;
        }
        if let Some(value) = text.strip_prefix(&prefix) {
            values.push(value.to_owned());
        }
    }
    values
}

/// Whether one command asks Cargo for help before any `--` (oxide#182):
/// `oxide <cmd> --help` and `oxide <cmd> -h` forward to Cargo's own help with
/// no pool, lease, admission or slot wait, exactly as `cargo <cmd> --help`.
/// Help after `--` belongs to the program Cargo runs, so it is not this.
pub fn cargo_help(args: &[OsString]) -> bool {
    args.iter()
        .take_while(|argument| *argument != "--")
        .any(|argument| matches!(argument.to_str(), Some("-h" | "--help")))
}

/// `--manifest-path` (or `-m`), for commands Oxide does not otherwise parse.
/// The path is kept exactly as given, including when it is not UTF-8.
pub fn manifest_path(args: &[OsString]) -> Option<PathBuf> {
    manifest_value_os(args).map(PathBuf::from)
}

/// `-p`/`--package` without any `@version` suffix, before any `--`.
pub fn package_selection(args: &[OsString]) -> Option<String> {
    let compact = args
        .iter()
        .take_while(|argument| *argument != "--")
        .filter_map(|argument| argument.to_str())
        .find_map(|text| text.strip_prefix("-p").filter(|rest| !rest.is_empty()));
    let spec = flag_value(args, "--package")
        .or_else(|| flag_value(args, "-p"))
        .or_else(|| compact.map(str::to_owned))?;
    Some(spec.split('@').next().unwrap_or_default().to_owned())
}

/// What the guarded command asks of Cargo's dependency resolution.
#[derive(Debug, Default, Eq, PartialEq)]
pub struct Resolution {
    /// Its `--locked`, `--frozen`, `--offline`, `--config`, `-Z` and
    /// `--lockfile-path` arguments before any `--`, unchanged and in order.
    /// Cargo merges them with inherited configuration and environment, so
    /// precedence stays Cargo's.
    pub args: Vec<OsString>,
    /// `-h` or `--help`: Cargo prints help and resolves nothing.
    pub help: bool,
    /// For a built-in Cargo command that resolves the workspace, and only
    /// when it passes no `-Z` of its own: its Cargo arguments with
    /// `-Z oxide-parse-check` before any `--`. Cargo parses every argument,
    /// then refuses the unknown `-Z` before it loads the workspace, so the
    /// call has no effects and tells whether Cargo accepts the command.
    pub parse_check: Option<Vec<OsString>>,
}

/// Built-in Cargo commands whose run resolves the workspace and writes a
/// missing lock file (`run` builds through `build`).
const RESOLVING: [&str; 7] = ["build", "check", "test", "bench", "doc", "rustc", "rustdoc"];
pub const PARSE_CHECK: &str = "oxide-parse-check";

impl Resolution {
    fn has(&self, flag: &str) -> bool {
        self.args.iter().any(|argument| argument == flag)
    }

    /// `--locked` or `--frozen`: Cargo must not write the lock file.
    pub fn locked(&self) -> bool {
        self.has("--locked") || self.has("--frozen")
    }

    /// `--offline` or `--frozen`: offline whatever config or environment say.
    pub fn offline(&self) -> bool {
        self.has("--offline") || self.has("--frozen")
    }

    /// `--lockfile-path`: the lock file is not the workspace's `Cargo.lock`.
    pub fn moves_lockfile(&self) -> bool {
        self.args.iter().any(|argument| {
            argument == "--lockfile-path"
                || argument
                    .to_str()
                    .is_some_and(|text| text.starts_with("--lockfile-path="))
        })
    }
}

/// The resolution request in a leased command's Cargo arguments.
pub fn resolution(cargo_args: &[OsString]) -> Resolution {
    let mut request = Resolution::default();
    let mut iter = cargo_args.iter().skip(1);
    while let Some(argument) = iter.next() {
        let text = argument.to_str().unwrap_or_default();
        match text {
            "--" => break,
            "-h" | "--help" => request.help = true,
            "--locked" | "--frozen" | "--offline" => request.args.push(argument.clone()),
            "--config" | "-Z" | "--lockfile-path" => {
                request.args.push(argument.clone());
                request.args.extend(iter.next().cloned());
            }
            _ if text.starts_with("--config=")
                || text.starts_with("--lockfile-path=")
                || text.starts_with("-Z") =>
            {
                request.args.push(argument.clone());
            }
            _ => {}
        }
    }
    let resolving = cargo_args
        .first()
        .and_then(|command| command.to_str())
        .is_some_and(|command| RESOLVING.contains(&command));
    let own_unstable = request
        .args
        .iter()
        .any(|argument| argument.to_str().is_some_and(|text| text.starts_with("-Z")));
    if resolving && !own_unstable {
        let position = cargo_args
            .iter()
            .position(|argument| argument == "--")
            .unwrap_or(cargo_args.len());
        let mut check = cargo_args.to_vec();
        check.splice(
            position..position,
            [OsString::from("-Z"), OsString::from(PARSE_CHECK)],
        );
        request.parse_check = Some(check);
    }
    request
}

/// `run`: the `--bin`/`--example` name the caller selected, if any.
pub fn run_selection(cargo_args: &[OsString]) -> Option<String> {
    flag_value(cargo_args, "--bin").or_else(|| flag_value(cargo_args, "--example"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<OsString> {
        values.iter().map(OsString::from).collect()
    }

    #[test]
    fn no_dep_debug_is_consumed_as_an_explicit_quick_recipe() {
        let build = parse_leased("build", &args(&["--profile=quick", NO_DEP_DEBUG])).unwrap();
        assert_eq!(build.profile, Profile::Quick);
        assert!(build.no_dep_debug);
        assert_eq!(build.cargo_args, args(&["build"]));
        assert_ne!(build.recipe_key(), Profile::Quick.recipe_key());

        let bench = parse_leased("bench", &args(&[NO_DEP_DEBUG])).unwrap();
        assert!(bench.explicit_profile);
        assert_eq!(bench.cargo_args, args(&["bench", "--profile", "dev"]));

        let tool_arg = parse_leased("test", &args(&["--", NO_DEP_DEBUG])).unwrap();
        assert!(!tool_arg.no_dep_debug);
        assert_eq!(tool_arg.cargo_args, args(&["test", "--", NO_DEP_DEBUG]));
    }

    #[test]
    fn no_dep_debug_refuses_non_quick_profiles_and_exec() {
        for command in ["check", "doc", "custom-tool"] {
            for profile in [
                &["--profile", "debug"][..],
                &["--profile", "release"],
                &["--profile=release"],
                &["--release"],
                &["-r"],
            ] {
                let mut given = args(profile);
                given.push(OsString::from(NO_DEP_DEBUG));
                let error = parse_leased(command, &given).unwrap_err();
                assert_eq!(error, NO_DEP_DEBUG_QUICK_ONLY, "{command} {given:?}");
            }
        }
        let error = parse_exec(&args(&[NO_DEP_DEBUG, "--", "tool"])).unwrap_err();
        assert!(error.contains(NO_DEP_DEBUG_QUICK_ONLY));
        assert!(error.contains("Cargo has no environment override"));
        let exec = parse_exec(&args(&["--", "tool", NO_DEP_DEBUG]))
            .unwrap()
            .unwrap();
        assert_eq!(exec.tool, args(&["tool", NO_DEP_DEBUG]));
    }

    #[test]
    fn only_modelled_commands_and_building_builtins_have_profile_outputs() {
        for command in [
            "check", "build", "run", "test", "clippy", "doc", "bench", "rustc", "rustdoc", "fix",
        ] {
            assert!(models_profile_outputs(command), "{command}");
        }
        // An external or unknown subcommand is not modelled from its name: it
        // derives its member set from the receipt instead (oxide#164).
        for command in [
            "nextest",
            "deny",
            "audit",
            "outdated",
            "machete",
            "custom-tool",
        ] {
            assert!(!models_profile_outputs(command), "{command}");
        }
    }

    /// oxide#164: the derivation is the same one `exec` uses, and external
    /// subcommands reach it; modelled commands, building built-ins and an
    /// explicit `exec` declaration keep their own source of truth. Restoring
    /// the pre-#164 rule (`command == "exec"` alone) makes the external
    /// assertions here fail, which is the counterfactual for this change.
    #[test]
    fn external_subcommands_derive_from_the_receipt_like_exec() {
        assert!(derives_from_receipt("exec", &[]));
        assert!(!derives_from_receipt("exec", &["debug".to_owned()]));
        for command in ["nextest", "llvm-cov", "custom-tool", "miri"] {
            assert!(derives_from_receipt(command, &[]), "{command}");
        }
        // Modelled commands and the building built-ins are classified, never
        // derived.
        for command in [
            "check", "build", "run", "test", "clippy", "doc", "bench", "rustc", "rustdoc", "fix",
            "clean", "status", "outputs",
        ] {
            assert!(!derives_from_receipt(command, &[]), "{command}");
        }
    }

    #[test]
    fn classes_follow_the_workflow_table() {
        for command in ["check", "test", "clippy", "build", "run"] {
            assert_eq!(classify(command), Class::Modelled, "{command}");
        }
        for command in [
            "doc", "bench", "rustc", "rustdoc", "fix", "nextest", "llvm-cov",
        ] {
            assert_eq!(classify(command), Class::Building, "{command}");
        }
        for command in ["fmt", "tree", "metadata", "version", "fetch"] {
            assert_eq!(classify(command), Class::Plain, "{command}");
        }
        // The four scanner tools forward unchanged; unknown external
        // commands stay leased.
        for command in ["deny", "audit", "outdated", "machete"] {
            assert_eq!(classify(command), Class::Plain, "{command}");
        }
        for command in ["nextest", "llvm-cov", "watch", "expand"] {
            assert_eq!(classify(command), Class::Building, "{command}");
        }
        assert_eq!(classify("clean"), Class::Clean);
        assert_eq!(classify("status"), Class::Status);
        assert_eq!(classify("pool"), Class::Pool);
        assert_eq!(classify("exec"), Class::Exec);
        assert_eq!(classify("targets"), Class::Targets);
        assert_eq!(classify("outputs"), Class::Outputs);
        assert_eq!(classify("init"), Class::Init);
        assert_eq!(classify("new"), Class::New);
    }

    #[test]
    fn modelled_commands_consume_oxide_profiles_and_keep_cargo_defaults() {
        let quick = parse_leased("check", &args(&["-p", "demo"])).unwrap();
        assert_eq!(quick.profile, Profile::Quick);
        assert_eq!(quick.cargo_args, args(&["check", "-p", "demo"]));
        // Both spellings of `--profile debug` are Oxide's own: never
        // forwarded, even though Cargo 1.99 accepts `--profile debug`.
        for spelling in [&["--profile", "debug"][..], &["--profile=debug"]] {
            let mut given = spelling.to_vec();
            given.extend(["--", "--nocapture"]);
            let debug = parse_leased("test", &args(&given)).unwrap();
            assert_eq!(debug.profile, Profile::Debug);
            assert_eq!(debug.cargo_args, args(&["test", "--", "--nocapture"]));
        }
        let explicit = parse_leased("build", &args(&["--profile", "quick"])).unwrap();
        assert_eq!(explicit.profile, Profile::Quick);
        assert_eq!(explicit.cargo_args, args(&["build"]));
        let release = parse_leased("build", &args(&["--release"])).unwrap();
        assert_eq!(release.profile, Profile::Release);
        assert_eq!(release.cargo_args, args(&["build", "--release"]));
        let named = parse_leased(
            "clippy",
            &args(&["--profile=release", "--", "-D", "warnings"]),
        );
        assert_eq!(
            named.unwrap().cargo_args,
            args(&["clippy", "--release", "--", "-D", "warnings"])
        );
        assert!(parse_leased("build", &args(&["--release", "--profile=quick"])).is_err());
        assert!(parse_leased("build", &args(&["--profile", "dev"])).is_err());
        assert!(parse_leased("build", &args(&["--profile=quick", "--profile=debug"])).is_err());
    }

    #[test]
    fn recipes_tune_dev_and_keys_separate_them() {
        assert_eq!(
            Profile::Quick.dev_recipe(),
            &[
                ("CARGO_PROFILE_DEV_DEBUG", Some("line-tables-only")),
                ("CARGO_PROFILE_DEV_BUILD_OVERRIDE_DEBUG", None),
            ]
        );
        assert_eq!(
            Profile::Debug.dev_recipe(),
            &[
                ("CARGO_PROFILE_DEV_DEBUG", Some("full")),
                ("CARGO_PROFILE_DEV_BUILD_OVERRIDE_DEBUG", Some("full")),
            ]
        );
        assert_eq!(Profile::Release.dev_recipe(), []);
        let keys = [Profile::Quick, Profile::Debug, Profile::Release].map(Profile::recipe_key);
        assert_eq!(
            keys,
            ["quick:dev-recipe-2", "debug:dev-recipe-2", "release"]
        );
        // Version-1 keys were the bare labels; a changed recipe never meets
        // one. Release kept its recipe and its key.
        assert_ne!(Profile::Quick.recipe_key(), Profile::Quick.label());
        assert_ne!(Profile::Debug.recipe_key(), Profile::Debug.label());
        assert_eq!(Profile::Release.recipe_key(), Profile::Release.label());
    }

    #[test]
    fn run_builds_then_keeps_program_arguments() {
        let run = parse_leased(
            "run",
            &args(&[
                "--bin",
                "demo",
                "--message-format",
                "json",
                "--",
                "--flag",
                "x",
            ]),
        )
        .unwrap();
        // The caller's json variant is kept, not replaced.
        assert_eq!(
            run.cargo_args,
            args(&["build", "--bin", "demo", "--message-format=json"])
        );
        assert_eq!(run.program_args, args(&["--flag", "x"]));
        assert!(run.json_messages);
        assert_eq!(run_selection(&run.cargo_args).as_deref(), Some("demo"));
    }

    /// `run` must keep JSON to find the program, so a caller's json variant is
    /// forwarded as given, a human format refuses instead of being silently
    /// replaced, and no caller flag still asks Cargo to render diagnostics.
    #[test]
    fn run_message_format_keeps_json_and_refuses_a_human_format() {
        for variant in [
            "json",
            "json-render-diagnostics",
            "json-diagnostic-short",
            "json-diagnostic-rendered-ansi",
        ] {
            let joined = format!("--message-format={variant}");
            for given in [
                args(&["--message-format", variant]),
                args(&[joined.as_str()]),
            ] {
                let run = parse_leased("run", &given).unwrap();
                assert_eq!(
                    run.cargo_args,
                    args(&["build", joined.as_str()]),
                    "{given:?}"
                );
                assert!(run.json_messages, "{given:?}");
            }
        }
        // The last json variant wins, as before.
        let repeated = parse_leased(
            "run",
            &args(&[
                "--message-format=json",
                "--message-format=json-diagnostic-short",
            ]),
        )
        .unwrap();
        assert_eq!(
            repeated.cargo_args,
            args(&["build", "--message-format=json-diagnostic-short"])
        );
        // No caller format: Oxide still reads Cargo's JSON, and prints nothing.
        let implicit = parse_leased("run", &args(&["--bin", "demo"])).unwrap();
        assert_eq!(
            implicit.cargo_args,
            args(&[
                "build",
                "--bin",
                "demo",
                "--message-format=json-render-diagnostics"
            ])
        );
        assert!(!implicit.json_messages);
        // A human format refuses by name and names the variants that work.
        for refused in ["short", "human"] {
            let given = format!("--message-format={refused}");
            let error = parse_leased("run", &args(&[given.as_str()])).unwrap_err();
            assert!(error.contains("--message-format"), "{error}");
            assert!(
                error.contains("refused") && error.contains("json"),
                "{error}"
            );
        }
        // A json-prefixed value is kept and left to Cargo's own validation,
        // rather than Oxide guessing which json variants a later Cargo adds.
        let unknown = parse_leased("run", &args(&["--message-format=json-bogus"])).unwrap();
        assert_eq!(
            unknown.cargo_args,
            args(&["build", "--message-format=json-bogus"])
        );
        // After `--` the flag belongs to the program.
        let program = parse_leased("run", &args(&["--", "--message-format=short"])).unwrap();
        assert_eq!(program.program_args, args(&["--message-format=short"]));
        assert_eq!(
            program.cargo_args,
            args(&["build", "--message-format=json-render-diagnostics"])
        );
        assert!(!program.json_messages);
    }

    /// One non-UTF-8 argument must not hide a later `--manifest-path`, and the
    /// path itself is kept as the caller gave it.
    #[test]
    fn a_non_utf8_argument_never_hides_the_manifest_path() {
        use std::os::unix::ffi::OsStringExt;
        let odd = OsString::from_vec(vec![b'a', 0xff, b'b']);
        let odd_path = OsString::from_vec(b"/w/\xfe/app/Cargo.toml".to_vec());
        let mut given = vec![odd.clone(), OsString::from("--manifest-path")];
        given.push(odd_path.clone());
        let parsed = parse_leased("check", &given).unwrap();
        assert_eq!(parsed.manifest_path, Some(PathBuf::from(odd_path.clone())));
        // The joined spelling is matched by bytes too.
        let mut joined = OsString::from("--manifest-path=");
        joined.push(&odd_path);
        assert_eq!(manifest_path(&[odd, joined]), Some(PathBuf::from(odd_path)));
    }

    #[test]
    fn nextest_run_verifies_behind_global_options() {
        let injected = args(&["nextest", "--manifest-path", "/repo/rust/Cargo.toml", "run"]);
        assert!(verifies("nextest", &injected));
        assert!(takes_platform("nextest", &injected));
        assert!(verifies(
            "nextest",
            &args(&["nextest", "--profile", "ci", "r"])
        ));
        assert!(!verifies("nextest", &args(&["nextest", "list"])));
        assert!(!verifies(
            "nextest",
            &args(&["nextest", "--manifest-path", "/w/Cargo.toml", "archive"])
        ));
        // The leased-invocation consequences the reviewer named: slot test
        // target sharing and the test-temp runner follow `test_args`.
        let parsed = parse_leased(
            "nextest",
            &args(&["--manifest-path", "/repo/rust/Cargo.toml", "run"]),
        )
        .unwrap();
        assert!(parsed.uses_slot_test_target());
        assert!(parsed.shares_test_slot());
    }

    #[test]
    fn the_short_manifest_flag_is_an_explicit_manifest() {
        for given in [
            args(&["-m", "other/Cargo.toml"]),
            args(&["-m=other/Cargo.toml"]),
            args(&["-mother/Cargo.toml"]),
            args(&["-qvmother/Cargo.toml"]),
            args(&["-v", "-m", "other/Cargo.toml"]),
        ] {
            let parsed = parse_leased("check", &given).unwrap();
            assert_eq!(
                parsed.manifest_path,
                Some(PathBuf::from("other/Cargo.toml")),
                "{given:?}"
            );
            assert_eq!(
                manifest_path(&given),
                Some(PathBuf::from("other/Cargo.toml")),
                "{given:?}"
            );
        }
        // After `--` the flag belongs to the program, not to Cargo.
        let parsed = parse_leased("check", &args(&["--", "-m", "other/Cargo.toml"])).unwrap();
        assert_eq!(parsed.manifest_path, None);
    }

    #[test]
    fn external_subcommands_are_untouched_and_builtins_translate_only_when_asked() {
        let tool = parse_leased("nextest", &args(&["run", "--cargo-profile", "debug"])).unwrap();
        assert_eq!(tool.profile, Profile::Quick);
        assert_eq!(
            tool.cargo_args,
            args(&["nextest", "run", "--cargo-profile", "debug"])
        );
        let doc = parse_leased("doc", &args(&["--no-deps"])).unwrap();
        assert_eq!(doc.cargo_args, args(&["doc", "--no-deps"]));
        let doc = parse_leased("doc", &args(&["--profile", "debug", "--no-deps"])).unwrap();
        assert_eq!(doc.profile, Profile::Debug);
        assert_eq!(doc.cargo_args, args(&["doc", "--no-deps"]));
        // `bench` keeps its own release-based default; an explicit quick or
        // debug bench names `dev`, whose recipe the environment sets.
        let bench = parse_leased("bench", &args(&[])).unwrap();
        assert_eq!(bench.profile, Profile::Quick);
        assert_eq!(bench.cargo_args, args(&["bench"]));
        let bench = parse_leased("bench", &args(&["--profile", "quick"])).unwrap();
        assert_eq!(bench.profile, Profile::Quick);
        assert_eq!(bench.cargo_args, args(&["bench", "--profile", "dev"]));
        let bench = parse_leased("bench", &args(&["--profile", "debug"])).unwrap();
        assert_eq!(bench.profile, Profile::Debug);
        assert_eq!(bench.cargo_args, args(&["bench", "--profile", "dev"]));
        let bench = parse_leased("bench", &args(&["--release", "--", "--exact"])).unwrap();
        assert_eq!(bench.profile, Profile::Release);
        assert_eq!(
            bench.cargo_args,
            args(&["bench", "--release", "--", "--exact"])
        );
    }

    #[test]
    fn storage_placement_overrides_refuse() {
        for refused in [
            &["--target-dir", "x"][..],
            &["--target-dir=x"],
            &["--config", "build.build-dir='x'"],
            &["--config=build.target-dir=\"x\""],
            &["--config", "build.target_dir = 'x'"],
            &["--config", "build = { build-dir = 'x' }"],
            &["--config", "extra.toml"],
        ] {
            assert!(
                refuse_storage_overrides(&args(refused)).is_err(),
                "{refused:?}"
            );
            assert!(
                parse_leased("nextest", &args(refused)).is_err(),
                "{refused:?}"
            );
        }
        assert!(refuse_storage_overrides(&args(&["--config", "net.offline=true"])).is_ok());
        assert!(refuse_storage_overrides(&args(&["--", "--target-dir", "x"])).is_ok());
    }

    /// oxide#182: help before `--` is Cargo's help and never a leased
    /// command; help after `--` is the program's own argument. The
    /// counterfactual is the old behaviour: no detector, so `test --help`
    /// reached the lease and opened the pool before Cargo printed anything.
    #[test]
    fn help_before_a_double_dash_is_cargos_help() {
        assert!(cargo_help(&args(&["--help"])));
        assert!(cargo_help(&args(&["-h"])));
        assert!(cargo_help(&args(&["--locked", "--help"])));
        assert!(cargo_help(&args(&["-p", "app", "-h"])));
        assert!(!cargo_help(&args(&[])));
        assert!(!cargo_help(&args(&["--", "--help"])));
        assert!(!cargo_help(&args(&["--", "-h"])));
        assert!(!cargo_help(&args(&["--profile", "release"])));
        // A value that happens to contain help text is not help.
        assert!(!cargo_help(&args(&["--config", "net.offline=true"])));
    }

    #[test]
    fn exec_parses_oxide_options_and_keeps_the_command_exactly() {
        use std::os::unix::ffi::OsStringExt;
        let odd = OsString::from_vec(vec![b'a', 0xff, b'b']);
        let mut given = args(&[
            "--manifest-path",
            "app/Cargo.toml",
            "--profile=debug",
            "--",
            "npm",
            "run",
            "--profile",
            "release",
            "--target-dir=x",
            "--",
        ]);
        given.push(odd.clone());
        let parsed = parse_exec(&given).unwrap().unwrap();
        assert_eq!(parsed.command, "exec");
        assert_eq!(parsed.profile, Profile::Debug);
        assert_eq!(parsed.manifest_path, Some(PathBuf::from("app/Cargo.toml")));
        let mut tool = args(&["npm", "run", "--profile", "release", "--target-dir=x", "--"]);
        tool.push(odd);
        assert_eq!(parsed.tool, tool);
        assert!(parsed.cargo_args.is_empty() && parsed.target.is_none());
        let plain = parse_exec(&args(&["--", "tauri", "build"]))
            .unwrap()
            .unwrap();
        assert_eq!(plain.profile, Profile::Quick);
        assert_eq!(plain.manifest_path, None);
        let release = parse_exec(&args(&["--profile", "release", "--", "x"]))
            .unwrap()
            .unwrap();
        assert_eq!(release.profile, Profile::Release);
        assert_eq!(parse_exec(&args(&["--help"])), Ok(None));
        assert_eq!(parse_exec(&args(&["-h", "--", "x"])), Ok(None));
        // After `--`, help belongs to the tool.
        assert!(parse_exec(&args(&["--", "x", "--help"])).unwrap().is_some());
    }

    #[test]
    fn exec_refuses_malformed_input_before_any_effect() {
        for refused in [
            &[][..],
            &["tauri", "build"],
            &["--"],
            &["--", ""],
            &["--profile"],
            &["--profile", "dev", "--", "x"],
            &["--profile=quick", "--profile=debug", "--", "x"],
            &["--release", "--", "x"],
            &["--manifest-path"],
            &["--manifest-path=", "--", "x"],
            &[
                "--manifest-path",
                "a/Cargo.toml",
                "--manifest-path=b/Cargo.toml",
                "--",
                "x",
            ],
            &["--target-dir", "x", "--", "y"],
            &["--config", "build.build-dir='x'", "--", "y"],
            &["--offline", "--", "y"],
        ] {
            assert!(parse_exec(&args(refused)).is_err(), "{refused:?}");
        }
        let storage = parse_exec(&args(&["--target-dir=x", "--", "y"])).unwrap_err();
        assert!(storage.contains("Oxide places build output"), "{storage}");
    }

    #[test]
    fn package_selection_reads_every_form() {
        assert_eq!(
            package_selection(&args(&["-p", "app"])).as_deref(),
            Some("app")
        );
        assert_eq!(package_selection(&args(&["-papp"])).as_deref(), Some("app"));
        assert_eq!(
            package_selection(&args(&["--package=app@0.1.0"])).as_deref(),
            Some("app")
        );
        assert_eq!(package_selection(&args(&["--", "-p", "app"])), None);
    }

    #[test]
    fn resolution_args_mirror_lock_network_and_config_flags() {
        let parsed = parse_leased(
            "test",
            &args(&[
                "--locked",
                "-p",
                "app",
                "--frozen",
                "--offline",
                "--config",
                "net.offline=false",
                "--config=net.offline=true",
                "-Z",
                "unstable-options",
                "-Zno-index-update",
                "--lockfile-path",
                "/w/other.lock",
                "--features=locked",
                "--",
                "--locked",
                "--offline",
            ]),
        )
        .unwrap();
        assert_eq!(
            resolution(&parsed.cargo_args).args,
            args(&[
                "--locked",
                "--frozen",
                "--offline",
                "--config",
                "net.offline=false",
                "--config=net.offline=true",
                "-Z",
                "unstable-options",
                "-Zno-index-update",
                "--lockfile-path",
                "/w/other.lock",
            ])
        );
        let request = resolution(&parsed.cargo_args);
        assert!(request.locked() && request.offline() && request.moves_lockfile());
        assert!(!request.help);
        assert_eq!(request.parse_check, None, "the command passes its own -Z");
        // No restriction requested: Cargo's own defaults.
        let plain = parse_leased("check", &args(&["-p", "app"])).unwrap();
        let plain = resolution(&plain.cargo_args);
        assert!(plain.args.is_empty() && !plain.help);
        assert_eq!(
            plain.parse_check,
            Some(args(&["check", "-p", "app", "-Z", PARSE_CHECK]))
        );
        let locked = resolution(
            &parse_leased("test", &args(&["--locked"]))
                .unwrap()
                .cargo_args,
        );
        assert!(locked.locked() && !locked.offline() && !locked.moves_lockfile());
        let offline = resolution(
            &parse_leased("test", &args(&["--offline"]))
                .unwrap()
                .cargo_args,
        );
        assert!(!offline.locked() && offline.offline());
        // Help resolves nothing; after `--` it is the test binary's.
        let help = parse_leased("test", &args(&["--locked", "--help"])).unwrap();
        assert!(resolution(&help.cargo_args).help);
        let short = parse_leased("build", &args(&["-h"])).unwrap();
        assert!(resolution(&short.cargo_args).help);
        let forwarded = parse_leased("test", &args(&["--", "--help"])).unwrap();
        assert!(!resolution(&forwarded.cargo_args).help);
        // The parse check goes before `--`, so it never reaches a test binary.
        assert_eq!(
            resolution(&forwarded.cargo_args).parse_check,
            Some(args(&["test", "-Z", PARSE_CHECK, "--", "--help"]))
        );
        // External subcommands are scanned after their name too, and have no
        // parse check: Cargo does not parse their arguments.
        let external = parse_leased("nextest", &args(&["run", "--frozen"])).unwrap();
        assert_eq!(resolution(&external.cargo_args).args, args(&["--frozen"]));
        assert_eq!(resolution(&external.cargo_args).parse_check, None);
        let clippy = parse_leased("clippy", &args(&[])).unwrap();
        assert_eq!(resolution(&clippy.cargo_args).parse_check, None);
    }

    #[test]
    fn manifest_path_and_target_are_observed() {
        let parsed = parse_leased(
            "build",
            &args(&[
                "--manifest-path=/w/Cargo.toml",
                "--target",
                "x86_64-apple-darwin",
            ]),
        )
        .unwrap();
        assert_eq!(parsed.manifest_path, Some(PathBuf::from("/w/Cargo.toml")));
        assert_eq!(parsed.target.as_deref(), Some("x86_64-apple-darwin"));
    }

    #[test]
    fn exec_usage_lists_output_member_option() {
        assert!(EXEC_USAGE.contains("--output <member>"));
    }
}
