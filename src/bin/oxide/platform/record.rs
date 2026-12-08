//! The `--run-result` record: Barge's `RunResult` as JSON, for review
//! evidence. A file exists only for a run whose outcome is confirmed.

use super::constraint;
use super::source::Snapshot;
use crate::cli::Invocation;
use barge::run::{LogRef, RunOutcome, RunResult};
use std::ffi::OsStr;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

/// The machine name of a run on this host.
const LOCAL: &str = "local";

/// Remove an earlier run's record, so a run that ends without one leaves none.
/// Any other file at the path is refused, never replaced.
pub(super) fn clear(path: &Path) -> Result<bool, String> {
    let shown = path.display();
    match std::fs::read(path) {
        Ok(bytes) => {
            if !bytes.is_empty() && serde_json::from_slice::<RunResult>(&bytes).is_err() {
                return Err(format!(
                    "--run-result {shown} exists and is not a run result; name another file"
                ));
            }
            std::fs::remove_file(path)
                .map(|()| true)
                .map_err(|error| format!("cannot replace --run-result {shown}: {error}"))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if path.parent().is_some_and(Path::is_dir) {
                Ok(false)
            } else {
                Err(format!(
                    "--run-result {shown}: its directory does not exist"
                ))
            }
        }
        Err(error) => Err(format!("cannot read --run-result {shown}: {error}")),
    }
}

/// Publish the whole record or none of it, with Oxide's extra fields when set.
#[allow(
    clippy::option_option,
    reason = "The wire format distinguishes an absent field from an explicit null"
)]
fn write_with_extras(
    path: &Path,
    result: &RunResult,
    requested_toolchain: Option<Option<&str>>,
    requested_platform: Option<&str>,
    artifacts: Option<&super::artifacts::Plan>,
) -> Result<(), String> {
    let mut value = serde_json::to_value(result).map_err(|error| failed(path, &error))?;
    if let Some(object) = value.as_object_mut() {
        if let Some(toolchain) = requested_toolchain {
            let toolchain = toolchain.map_or(serde_json::Value::Null, serde_json::Value::from);
            object.insert("requested_toolchain".to_owned(), toolchain);
        }
        if let Some(platform) = requested_platform {
            object.insert(
                "requested_platform".to_owned(),
                serde_json::Value::from(platform),
            );
        }
        if let Some(artifacts) = artifacts {
            object.insert(
                "artifact_paths".to_owned(),
                serde_json::to_value(artifacts.artifact_paths())
                    .map_err(|error| failed(path, &error))?,
            );
        }
    }
    let bytes = serde_json::to_vec_pretty(&value).map_err(|error| failed(path, &error))?;
    publish(path, bytes)
}

/// A remote run's record: Barge's result plus `requested_toolchain` (the
/// `RUSTUP_TOOLCHAIN` the request sent, or null when the checkout or the
/// machine chose it) and `requested_platform` (the requested platform string,
/// including any `+need` suffixes). Barge's `toolchain` stays the compiler the
/// machine reported, and `platform` stays its concrete platform.
pub(super) fn write_remote(
    path: &Path,
    result: &RunResult,
    requested: Option<&str>,
    requested_platform: &str,
    artifacts: Option<&super::artifacts::Plan>,
) -> Result<(), String> {
    write_with_extras(
        path,
        result,
        Some(requested),
        Some(requested_platform),
        artifacts,
    )
}

fn failed(path: &Path, error: &dyn std::fmt::Display) -> String {
    format!("cannot write --run-result {}: {error}", path.display())
}

fn publish(path: &Path, mut bytes: Vec<u8>) -> Result<(), String> {
    bytes.push(b'\n');
    let mut name = path.file_name().unwrap_or_default().to_owned();
    name.push(format!(".{}.tmp", std::process::id()));
    let temporary = path.with_file_name(name);
    std::fs::write(&temporary, bytes)
        .and_then(|()| std::fs::rename(&temporary, path))
        .map_err(|error| {
            let _ = std::fs::remove_file(&temporary);
            failed(path, &error)
        })
}

/// A local run's record, filled in before Cargo starts and written once its
/// outcome is confirmed.
#[derive(Debug)]
pub(crate) struct LocalRecord {
    path: PathBuf,
    result: RunResult,
    requested_platform: Option<String>,
}

impl LocalRecord {
    pub(super) fn prepare(
        path: PathBuf,
        invocation: &Invocation,
        source: &Snapshot,
        requested_platform: Option<&str>,
    ) -> Self {
        let cargo = crate::runner::cargo_build_command(invocation);
        let command = std::iter::once("cargo".to_owned())
            .chain(
                cargo
                    .get_args()
                    .map(|argument| argument.to_string_lossy().into_owned()),
            )
            .collect();
        Self {
            path,
            result: RunResult {
                machine: LOCAL.to_owned(),
                platform: constraint::host(),
                repo: source.repo.clone(),
                base: source.base.clone(),
                patch_digest: source.patch.as_ref().map(|patch| patch.digest.clone()),
                tree: source.tree.clone(),
                toolchain: rustc_version(),
                command,
                cwd: None,
                started_ms: 0,
                finished_ms: 0,
                waking_ms: None,
                outcome: RunOutcome::Cancelled,
                failed_stage: None,
                log: LogRef {
                    digest: String::new(),
                    location: String::new(),
                },
                area: None,
                outputs: Vec::new(),
                source_mode: None,
                image: None,
                mode: None,
                labels: Vec::new(),
            },
            requested_platform: requested_platform.map(str::to_owned),
        }
    }

    pub(crate) fn finish(
        mut self,
        outcome: RunOutcome,
        started: Option<Instant>,
    ) -> Result<(), String> {
        let now = crate::process::now_ms();
        let elapsed = started.map_or(0, |started| {
            u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
        });
        self.result.started_ms = now.saturating_sub(elapsed);
        self.result.finished_ms = now;
        self.result.outcome = outcome;
        write_with_extras(
            &self.path,
            &self.result,
            None,
            self.requested_platform.as_deref(),
            None,
        )
    }
}

/// The compiler program, as cargo reads it: `RUSTC` when set.
fn compiler() -> std::ffi::OsString {
    std::env::var_os("RUSTC")
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "rustc".into())
}

fn output_text(command: &mut Command) -> Option<String> {
    let output = crate::budget::output(command).ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
        .filter(|text| !text.is_empty())
}

/// `rustc --version` as the command's own directory resolves it.
pub(super) fn rustc_version() -> Option<String> {
    output_text(Command::new(compiler()).arg("--version"))
}

/// The release a machine can name for the local toolchain, or why none can be
/// named. Only an official toolchain qualifies: `RUSTC` must be unset, the
/// `rustc` that PATH resolves must be rustup's proxy, and rustup must name the
/// active toolchain `<release>-<host triple>` (or `stable-<host triple>`).
pub(super) fn portable_release() -> Result<String, String> {
    if std::env::var_os("RUSTC").is_some_and(|value| !value.is_empty()) {
        return Err("RUSTC names a compiler the machine cannot have".to_owned());
    }
    portable_release_on(std::env::var_os("PATH").as_deref())
}

/// [`portable_release`] for a given PATH, where the local command finds `rustc`.
pub(super) fn portable_release_on(path: Option<&OsStr>) -> Result<String, String> {
    let rustc = on_path(path, "rustc").ok_or("rustc is not on PATH")?;
    let rustup = on_path(path, "rustup").ok_or("rustup is not on PATH")?;
    if !same_file(&rustc, &rustup) {
        return Err(
            "the rustc on PATH is not rustup's proxy, so it is not an official toolchain"
                .to_owned(),
        );
    }
    let line = output_text(Command::new(&rustc).arg("--version"))
        .ok_or("the local rustc version cannot be read")?;
    let verbose = output_text(Command::new(&rustc).arg("-vV")).ok_or("rustc -vV cannot be read")?;
    let active = output_text(Command::new(&rustup).args(["show", "active-toolchain"]))
        .and_then(|text| text.split_whitespace().next().map(str::to_owned))
        .ok_or("rustup cannot name the active toolchain")?;
    release_of(&line, &verbose, &active)
}

/// The file `name` resolves to on `path`, which is how the command finds it.
fn on_path(path: Option<&OsStr>, name: &str) -> Option<PathBuf> {
    std::env::split_paths(path?)
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
}

/// Whether two paths name the same file, so a hard link or symlink counts.
fn same_file(first: &Path, second: &Path) -> bool {
    match (std::fs::metadata(first), std::fs::metadata(second)) {
        (Ok(first), Ok(second)) => first.dev() == second.dev() && first.ino() == second.ino(),
        _ => false,
    }
}

/// The pure decision behind [`portable_release`]: `version_line` is
/// `rustc --version`, `verbose` is `rustc -vV`, and `active` is the first word
/// of `rustup show active-toolchain`.
pub(super) fn release_of(
    version_line: &str,
    verbose: &str,
    active: &str,
) -> Result<String, String> {
    let mut words = version_line.split_whitespace();
    let version = match (words.next(), words.next()) {
        (Some("rustc"), Some(version)) if plain_release(version) => version,
        _ => {
            return Err(format!(
                "the local compiler {} is not a release",
                crate::config::bounded(version_line)
            ))
        }
    };
    let host = verbose
        .lines()
        .find_map(|line| line.strip_prefix("host: "))
        .map(str::trim)
        .filter(|host| !host.is_empty())
        .ok_or("rustc -vV names no host")?;
    let suffix = format!("-{host}");
    let channel = active.strip_suffix(suffix.as_str()).unwrap_or("");
    if channel == version || channel == "stable" {
        Ok(version.to_owned())
    } else {
        Err(format!(
            "the active toolchain {} is not an official release",
            crate::config::bounded(active)
        ))
    }
}

/// `X.Y.Z` with decimal parts only: no pre-release tag, no host triple.
fn plain_release(version: &str) -> bool {
    let parts: Vec<&str> = version.split('.').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
}
