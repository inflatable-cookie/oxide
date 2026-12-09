//! Local cross builds: the `--glibc` zigbuild recipe, the readiness check that
//! runs before a lease, and the `oxide targets --json` query.
//!
//! The toolchain is the one `rustc` selects in the inherited directory and
//! environment, as for the slot key. Nothing here installs anything: every
//! `rustc` query turns rustup's automatic install off.

use crate::cli::Invocation;
use crate::{budget, cargo_home, identity, layout};
use serde_json::{json, Value};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

pub const GLIBC: &str = "--glibc";
/// The version of the `oxide targets --json` shape.
const SCHEMA: &str = "oxide.targets/1";
const GNU_SUFFIX: &str = "-linux-gnu";
const USAGE: &str = "\
USAGE:
    oxide targets --json

Reports the toolchain this directory selects, the targets whose standard
library it has, and whether the `oxide build --glibc` recipe is available.
No pool, lease or install. In a Barge slot, probes the tool caches.
";

/// Refuse a `--glibc` that does not fit the command, before any effect.
pub fn validate(command: &str, glibc: &str, targets: &[String]) -> Result<(), String> {
    if command == "run" {
        return Err(format!(
            "{GLIBC} is for `oxide build`: `oxide run` would have to execute a binary cross-built for Linux. Build it with `oxide build`, then run it on a Linux host"
        ));
    }
    if command != "build" {
        return Err(format!(
            "{GLIBC} is for `oxide build`, not `oxide {command}`"
        ));
    }
    let number = |part: &str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
    if !glibc
        .split_once('.')
        .is_some_and(|(major, minor)| number(major) && number(minor))
    {
        return Err(format!(
            "{GLIBC} takes a glibc version such as 2.35, not {glibc}"
        ));
    }
    match targets {
        [target] if target.ends_with(GNU_SUFFIX) && layout::plain_triple(target) => Ok(()),
        [] => Err(format!(
            "{GLIBC} needs --target with a *{GNU_SUFFIX} triple, such as x86_64-unknown-linux-gnu"
        )),
        [target] => Err(format!(
            "{GLIBC} needs a *{GNU_SUFFIX} --target, not {target}"
        )),
        _ => Err(format!("{GLIBC} takes exactly one --target")),
    }
}

pub enum ZigbuildCache {
    Salt(String),
    Bypass,
}

/// Direct zigbuilds need explicit targets; unknown arguments fail closed.
pub fn exec_cache_salt(invocation: &Invocation) -> Option<ZigbuildCache> {
    let args = if invocation.command == "exec" {
        let (program, args) = invocation.tool.split_first()?;
        match Path::new(program).file_name()?.to_str()? {
            "cargo" => {
                let args = if args
                    .first()
                    .and_then(|a| a.to_str())
                    .is_some_and(|a| a.starts_with('+') && a.len() > 1)
                {
                    &args[1..]
                } else {
                    args
                };
                if args.first()? != "zigbuild" {
                    return args
                        .iter()
                        .any(|arg| arg == "zigbuild")
                        .then_some(ZigbuildCache::Bypass);
                }
                &args[1..]
            }
            "cargo-zigbuild" => {
                if args.first().is_some_and(|a| a == "zigbuild") {
                    &args[1..]
                } else {
                    args
                }
            }
            _ => return None,
        }
    } else if invocation.command == "zigbuild" {
        &invocation.cargo_args[1..]
    } else {
        return None;
    };
    Some(match zigbuild_target_salt(args) {
        Some(salt) => ZigbuildCache::Salt(salt),
        None => ZigbuildCache::Bypass,
    })
}

fn zigbuild_target_salt(args: &[OsString]) -> Option<String> {
    let mut targets = Vec::new();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let arg = arg.to_str()?;
        let target = if arg == "--target" {
            Some(args.next()?.to_str()?)
        } else if let Some(target) = arg.strip_prefix("--target=") {
            Some(target)
        } else if matches!(
            arg,
            "--release"
                | "-r"
                | "--locked"
                | "--frozen"
                | "--offline"
                | "--verbose"
                | "-v"
                | "--quiet"
                | "-q"
        ) {
            None
        } else {
            return None;
        };
        if let Some(target) = target {
            let (triple, floor) = target.split_once('.')?;
            let (major, minor) = floor.split_once('.')?;
            if !layout::plain_triple(triple)
                || !triple.ends_with(GNU_SUFFIX)
                || major.is_empty()
                || minor.is_empty()
                || !major.bytes().all(|b| b.is_ascii_digit())
                || !minor.bytes().all(|b| b.is_ascii_digit())
            {
                return None;
            }
            targets.push(target);
        }
    }
    if targets.is_empty() {
        return None;
    }
    Some(format!(
        "zigbuild:targets={}",
        serde_json::to_string(&targets).ok()?
    ))
}

/// `cargo build ... --target <t>` as `cargo zigbuild ... --target <t>.<glibc>`.
/// `options` start with `build` and hold nothing after a `--`.
pub fn zigbuild_options(options: &[OsString], glibc: &str) -> Vec<OsString> {
    let mut options = options.to_vec();
    if let Some(subcommand) = options.first_mut() {
        *subcommand = OsString::from("zigbuild");
    }
    let floor = format!(".{glibc}");
    let mut value_next = false;
    for option in &mut options {
        if std::mem::take(&mut value_next) || option.as_encoded_bytes().starts_with(b"--target=") {
            option.push(&floor);
        } else {
            value_next = option == "--target";
        }
    }
    options
}

/// One external program the recipe needs.
#[derive(Debug)]
struct Tool {
    path: PathBuf,
    version: String,
}

impl Tool {
    fn json(&self) -> Value {
        json!({"path": self.path.to_string_lossy(), "version": self.version})
    }
}

/// Why a tool is unavailable and what the caller can do about it.
#[derive(Debug)]
struct Missing {
    tool: &'static str,
    reason: String,
    fix: &'static str,
}

impl Missing {
    fn describe(&self) -> String {
        format!("{}; {}", self.reason, self.fix)
    }
}

/// A `--glibc` build that passed the readiness check.
#[derive(Debug)]
pub struct Zigbuild {
    glibc: String,
    zig: Tool,
    wrapper: Tool,
}

impl Zigbuild {
    /// Everything about the recipe that changes what gets compiled or linked.
    /// It partitions both the slot key and the compiler cache.
    pub fn identity(&self) -> String {
        format!(
            "zigbuild:glibc={}:zig={}:cargo-zigbuild={}",
            self.glibc, self.zig.version, self.wrapper.version
        )
    }

    /// Pin the recipe in the child's environment. Apply after the compiler
    /// cache, which clears inherited `KACHE_*` variables.
    pub fn apply(&self, command: &mut Command, cache: &Path) {
        // cargo-zigbuild otherwise prefers `python -m ziglang` over the zig
        // that was checked and keyed.
        command
            .env("CARGO_ZIGBUILD_CACHE_DIR", cache.join("cargo-zigbuild"))
            .env("ZIG_GLOBAL_CACHE_DIR", cache.join("zig"))
            .env("CARGO_ZIGBUILD_ZIG_COMMAND", &self.zig.path)
            .env_remove("CARGO_ZIGBUILD_ZIG_COMMAND_ARGS")
            .env_remove("CARGO_ZIGBUILD_ZIG_VERSION")
            // Kache leaves the `-C linker` path out of its key, and the glibc
            // floor lives only in that linker script: unsalted, one floor's
            // cached executable answers for another.
            .env("KACHE_KEY_SALT", self.identity());
    }

    pub fn note(&self) -> String {
        format!("zigbuild, glibc {}", self.glibc)
    }

    pub fn prepare_cache(&self, base: &Path) -> Result<PathBuf, String> {
        prepare_cache(base, &self.wrapper.version)
    }
}

/// Each held slot has its own persistent tool caches. cargo-zigbuild writes
/// wrappers in place, so they must not be shared by concurrent slots.
fn prepare_cache(base: &Path, version: &str) -> Result<PathBuf, String> {
    if !matches!(
        Path::new(version)
            .components()
            .collect::<Vec<_>>()
            .as_slice(),
        [std::path::Component::Normal(_)]
    ) {
        return Err("cargo-zigbuild reported an invalid cache version".to_owned());
    }
    let cache = base.join("oxide-cross-cache");
    for path in [
        cache.join("cargo-zigbuild/cargo-zigbuild").join(version),
        cache.join("zig"),
    ] {
        fs::create_dir_all(&path)
            .and_then(|()| tempfile::NamedTempFile::new_in(&path).map(|_| ()))
            .map_err(|error| {
                format!("cannot write cross-build cache {}: {error}", path.display())
            })?;
    }
    Ok(cache)
}

/// Refuse a `build --target` that cannot succeed, before any pool or slot
/// effect. Returns the zigbuild recipe for a `--glibc` build.
pub fn check(invocation: &Invocation) -> Result<Option<Zigbuild>, String> {
    if invocation.command != "build" {
        return Ok(None);
    }
    // A JSON specification or path is not a rustup target; Cargo judges it.
    let targets: Vec<&str> = invocation
        .targets
        .iter()
        .map(String::as_str)
        .filter(|target| layout::plain_triple(target))
        .collect();
    if targets.is_empty() {
        return Ok(None);
    }
    let glibc = invocation.glibc.as_deref();
    let mut problems = Vec::new();
    match missing_targets(&targets) {
        Ok(missing) => problems.extend(missing),
        Err(reason) if glibc.is_some() => problems.push(reason),
        // A plain `--target` Oxide cannot judge is left for Cargo to report.
        Err(_) => {}
    }
    let Some(glibc) = glibc else {
        return if problems.is_empty() {
            Ok(None)
        } else {
            Err(refusal(&problems))
        };
    };
    problems.extend(targets.iter().filter_map(|target| linker_override(target)));
    let (zig, wrapper) = (zig(), cargo_zigbuild());
    problems.extend(
        [zig.as_ref().err(), wrapper.as_ref().err()]
            .into_iter()
            .flatten()
            .map(Missing::describe),
    );
    if let (Some(cache), Ok(wrapper)) = (crate::runner::barge_slot()?, &wrapper) {
        if let Err(reason) = prepare_cache(&cache, &wrapper.version) {
            problems.push(reason);
        }
    }
    match (zig, wrapper) {
        (Ok(zig), Ok(wrapper)) if problems.is_empty() => Ok(Some(Zigbuild {
            glibc: glibc.to_owned(),
            zig,
            wrapper,
        })),
        _ => Err(refusal(&problems)),
    }
}

fn refusal(problems: &[String]) -> String {
    let message = if crate::runner::in_barge_slot_env() {
        "cannot cross-build on this machine"
    } else {
        "cannot cross-build, so no slot was taken"
    };
    format!("{message}: {}", problems.join(". Also: "))
}

/// cargo-zigbuild keeps a linker the caller already set, which would drop the
/// glibc floor without a word.
fn linker_override(target: &str) -> Option<String> {
    let name = format!(
        "CARGO_TARGET_{}_LINKER",
        target.to_ascii_uppercase().replace(['-', '.'], "_")
    );
    std::env::var_os(&name).map(|_| {
        format!("{name} is set, and it would replace the linker that applies {GLIBC}; unset it")
    })
}

/// One line per requested target whose standard library is missing. Empty when
/// the build may supply its own (`-Z build-std`, or a custom `--sysroot`).
fn missing_targets(targets: &[&str]) -> Result<Vec<String>, String> {
    let rustc = rustc_program();
    let release = rustc_field(&query(&rustc, &["-vV"])?, "release")?;
    let custom_sysroot = ["RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS"]
        .iter()
        .any(|name| std::env::var(name).is_ok_and(|flags| flags.contains("--sysroot")));
    if release.ends_with("-nightly")
        || release.ends_with("-dev")
        || std::env::var_os("RUSTC_BOOTSTRAP").is_some()
        || custom_sysroot
    {
        return Ok(Vec::new());
    }
    let mut missing = Vec::new();
    for target in targets {
        let libdir = query(&rustc, &["--print", "target-libdir", "--target", target])?;
        if has_core(Path::new(libdir.trim())) {
            continue;
        }
        let sysroot = sysroot(&rustc)?;
        missing.push(match toolchain_name(&sysroot) {
            Some(name) => format!(
                "toolchain {name}, which this build would use, lacks the {target} target; run `rustup target add --toolchain {name} {target}`"
            ),
            None => format!(
                "the toolchain at {} lacks the standard library for {target}; add it to that toolchain or select one that has it",
                sysroot.display()
            ),
        });
    }
    Ok(missing)
}

fn rustc_program() -> OsString {
    ["RUSTC", "CARGO_BUILD_RUSTC"]
        .iter()
        .find_map(|name| std::env::var_os(name).filter(|value| !value.is_empty()))
        .unwrap_or_else(|| OsString::from("rustc"))
}

/// Run one read-only query and return its standard output.
fn query(program: &OsStr, args: &[&str]) -> Result<String, String> {
    let mut command = Command::new(program);
    command.args(args).env("RUSTUP_AUTO_INSTALL", "0");
    let shown = || {
        format!(
            "`{} {}`",
            Path::new(program).file_name().unwrap_or(program).display(),
            args.join(" ")
        )
    };
    let output = budget::output(&mut command)
        .map_err(|error| format!("could not run {}: {error}", shown()))?;
    if !output.status.success() {
        return Err(format!(
            "{} failed: {}",
            shown(),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// One `name: value` line of `rustc -vV`.
fn rustc_field(version: &str, name: &str) -> Result<String, String> {
    version
        .lines()
        .find_map(|line| line.strip_prefix(name)?.strip_prefix(": "))
        .map(|value| value.trim().to_owned())
        .ok_or_else(|| format!("rustc -vV did not report its {name}"))
}

fn sysroot(rustc: &OsStr) -> Result<PathBuf, String> {
    Ok(PathBuf::from(query(rustc, &["--print", "sysroot"])?.trim()))
}

/// The rustup name of the toolchain at `sysroot`, when rustup installed it.
fn toolchain_name(sysroot: &Path) -> Option<String> {
    let home = std::env::var_os("RUSTUP_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| Some(PathBuf::from(std::env::var_os("HOME")?).join(".rustup")))?;
    let toolchains = fs::canonicalize(home.join("toolchains")).ok()?;
    if fs::canonicalize(sysroot.parent()?).ok()? != toolchains {
        return None;
    }
    sysroot.file_name()?.to_str().map(str::to_owned)
}

/// Whether a target library directory holds `core`, which every build needs.
fn has_core(libdir: &Path) -> bool {
    fs::read_dir(libdir).is_ok_and(|entries| {
        entries.flatten().any(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with("libcore-"))
                && entry.path().extension().is_some_and(|kind| kind == "rlib")
        })
    })
}

fn installed_targets(sysroot: &Path) -> Result<Vec<String>, String> {
    let rustlib = sysroot.join("lib/rustlib");
    let entries = fs::read_dir(&rustlib)
        .map_err(|error| format!("cannot read {}: {error}", rustlib.display()))?;
    let mut targets = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| format!("cannot read {}: {error}", rustlib.display()))?;
        if has_core(&entry.path().join("lib")) {
            targets.extend(entry.file_name().into_string().ok());
        }
    }
    targets.sort_unstable();
    Ok(targets)
}

fn path_directories() -> Vec<PathBuf> {
    std::env::var_os("PATH").map_or_default(|path| std::env::split_paths(&path).collect())
}

/// A bare name is searched for in `directories`; a path is taken as given.
fn find_program(name: &OsStr, directories: &[PathBuf]) -> Option<PathBuf> {
    if Path::new(name).components().count() > 1 {
        let path = std::path::absolute(name).ok()?;
        return identity::is_executable_file(&path).then_some(path);
    }
    directories
        .iter()
        .map(|directory| directory.join(name))
        .find(|candidate| identity::is_executable_file(candidate))
}

fn tool(
    name: &'static str,
    path: Option<PathBuf>,
    version_args: &[&str],
    fix: &'static str,
) -> Result<Tool, Missing> {
    let missing = |reason| Missing {
        tool: name,
        reason,
        fix,
    };
    let path = path.ok_or_else(|| missing(format!("{name} is not on PATH")))?;
    let output = query(path.as_os_str(), version_args).map_err(missing)?;
    // `zig version` prints the number alone; `cargo-zigbuild --version`
    // prints the program name first.
    let version = output
        .split_whitespace()
        .last()
        .ok_or_else(|| missing(format!("{name} reported no version")))?
        .to_owned();
    Ok(Tool { path, version })
}

/// The zig cargo-zigbuild would run: `CARGO_ZIGBUILD_ZIG_PATH`, else `zig`.
fn zig() -> Result<Tool, Missing> {
    let name = std::env::var_os("CARGO_ZIGBUILD_ZIG_PATH")
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| OsString::from("zig"));
    let fix = if cfg!(target_os = "macos") {
        "run `brew install zig`"
    } else {
        "install zig from https://ziglang.org/download/ and put it on PATH"
    };
    tool(
        "zig",
        find_program(&name, &path_directories()),
        &["version"],
        fix,
    )
}

/// The `cargo-zigbuild` that `cargo zigbuild` would run: Cargo searches
/// `$CARGO_HOME/bin` first when `PATH` does not already name it.
fn cargo_zigbuild() -> Result<Tool, Missing> {
    let mut directories = path_directories();
    let home = crate::runner::in_barge_slot_env()
        .then(crate::runner::barge_cargo_home)
        .flatten()
        .map_or_else(cargo_home::resolve, Ok);
    if let Ok(home) = home {
        let bin = home.join("bin");
        if !directories.contains(&bin) {
            directories.insert(0, bin);
        }
    }
    tool(
        "cargo-zigbuild",
        find_program(OsStr::new("cargo-zigbuild"), &directories),
        &["--version"],
        "run `cargo install --locked cargo-zigbuild`",
    )
}

fn report() -> Result<Value, String> {
    let rustc = rustc_program();
    let version = query(&rustc, &["-vV"])?;
    let sysroot = sysroot(&rustc)?;
    let targets = installed_targets(&sysroot)?;
    let zig = zig();
    let cargo_zigbuild = cargo_zigbuild();
    let cache_problem = match (crate::runner::barge_slot(), cargo_zigbuild.as_ref()) {
        (Err(reason), _) => Some(reason),
        (Ok(Some(cache)), Ok(wrapper)) => prepare_cache(&cache, &wrapper.version).err(),
        _ => None,
    };
    let ready = zig.is_ok() && cargo_zigbuild.is_ok() && cache_problem.is_none();
    let glibc_targets: Vec<&String> = targets
        .iter()
        .filter(|target| ready && target.ends_with(GNU_SUFFIX) && linker_override(target).is_none())
        .collect();
    let mut missing: Vec<Value> = [zig.as_ref().err(), cargo_zigbuild.as_ref().err()]
        .into_iter()
        .flatten()
        .map(|missing| json!({"tool": missing.tool, "reason": missing.reason, "fix": missing.fix}))
        .collect();
    if let Some(reason) = cache_problem {
        missing.push(json!({
            "tool": "cache",
            "reason": reason,
            "fix": "make the Barge slot cache writable"
        }));
    }
    Ok(json!({
        "schema": SCHEMA,
        "toolchain": {
            "name": toolchain_name(&sysroot),
            "release": rustc_field(&version, "release")?,
            "host": rustc_field(&version, "host")?,
            "sysroot": sysroot.to_string_lossy(),
        },
        "targets": targets,
        "zigbuild": {
            "available": ready,
            "zig": zig.as_ref().ok().map(Tool::json),
            "cargo_zigbuild": cargo_zigbuild.as_ref().ok().map(Tool::json),
            "targets": glibc_targets,
            "missing": missing,
        },
    }))
}

/// `oxide targets`: an inspection command.
pub fn run(args: &[OsString]) -> Result<u8, String> {
    match args {
        [flag] if flag == "--json" => {
            println!("{}", report()?);
            Ok(0)
        }
        [flag] if flag == "-h" || flag == "--help" => {
            print!("{USAGE}");
            Ok(0)
        }
        _ => Err("usage: oxide targets --json".to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<OsString> {
        values.iter().map(OsString::from).collect()
    }

    #[test]
    fn glibc_needs_build_a_version_and_one_gnu_target() {
        let gnu = vec!["aarch64-unknown-linux-gnu".to_owned()];
        assert_eq!(validate("build", "2.35", &gnu), Ok(()));
        for version in ["2", "2.", ".35", "2.35.1", "v2.35", "2.x"] {
            let error = validate("build", version, &gnu).unwrap_err();
            assert!(error.contains("such as 2.35"), "{version}: {error}");
        }
        assert!(validate("build", "2.35", &[])
            .unwrap_err()
            .contains("needs --target"));
        for target in [
            "aarch64-apple-darwin",
            "x86_64-unknown-linux-musl",
            "armv7-unknown-linux-gnueabihf",
            "aarch64-unknown-linux-gnu.2.17",
            "specs/custom-linux-gnu",
        ] {
            let error = validate("build", "2.35", &[target.to_owned()]).unwrap_err();
            assert!(error.contains(target), "{error}");
        }
        let two = [gnu[0].clone(), "x86_64-unknown-linux-gnu".to_owned()];
        assert!(validate("build", "2.35", &two)
            .unwrap_err()
            .contains("exactly one"));
        assert!(validate("run", "2.35", &gnu)
            .unwrap_err()
            .contains("run it on a Linux host"));
        assert!(validate("check", "2.35", &gnu)
            .unwrap_err()
            .contains("not `oxide check`"));
    }

    #[test]
    fn zigbuild_renames_the_command_and_floors_only_the_target() {
        assert_eq!(
            zigbuild_options(
                &args(&[
                    "build",
                    "--bin",
                    "app",
                    "--target",
                    "t-linux-gnu",
                    "--release"
                ]),
                "2.35"
            ),
            args(&[
                "zigbuild",
                "--bin",
                "app",
                "--target",
                "t-linux-gnu.2.35",
                "--release"
            ])
        );
        assert_eq!(
            zigbuild_options(&args(&["build", "--target=t-linux-gnu"]), "2.17"),
            args(&["zigbuild", "--target=t-linux-gnu.2.17"])
        );
    }

    #[test]
    fn the_recipe_identity_changes_with_every_input() {
        let recipe = |glibc: &str, zig: &str, wrapper: &str| {
            let tool = |version: &str| Tool {
                path: PathBuf::from("/t"),
                version: version.to_owned(),
            };
            Zigbuild {
                glibc: glibc.to_owned(),
                zig: tool(zig),
                wrapper: tool(wrapper),
            }
            .identity()
        };
        let base = recipe("2.35", "0.17.1", "0.24.1");
        assert_ne!(base, recipe("2.17", "0.17.1", "0.24.1"));
        assert_ne!(base, recipe("2.35", "0.18.0", "0.24.1"));
        assert_ne!(base, recipe("2.35", "0.17.1", "0.25.0"));
    }

    #[test]
    fn rustc_fields_are_read_by_exact_name() {
        let version = "rustc 1.100.0\nhost: aarch64-apple-darwin\nrelease: 1.100.0\n";
        assert_eq!(rustc_field(version, "release").unwrap(), "1.100.0");
        assert_eq!(
            rustc_field(version, "host").unwrap(),
            "aarch64-apple-darwin"
        );
        assert!(rustc_field(version, "commit-hash").is_err());
    }
}
