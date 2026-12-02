//! The `--run-result` record: Barge's `RunResult` as JSON, for review
//! evidence. A file exists only for a run whose outcome is confirmed.

use super::constraint;
use super::source::Snapshot;
use crate::cli::Invocation;
use barge::run::{LogRef, RunOutcome, RunResult};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

/// The machine name of a run on this host.
const LOCAL: &str = "local";

/// Remove an earlier run's record, so a run that ends without one leaves none.
/// Any other file at the path is refused, never replaced.
pub(super) fn clear(path: &Path) -> Result<(), String> {
    let shown = path.display();
    match std::fs::read(path) {
        Ok(bytes) => {
            if !bytes.is_empty() && serde_json::from_slice::<RunResult>(&bytes).is_err() {
                return Err(format!(
                    "--run-result {shown} exists and is not a run result; name another file"
                ));
            }
            std::fs::remove_file(path)
                .map_err(|error| format!("cannot replace --run-result {shown}: {error}"))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if path.parent().is_some_and(Path::is_dir) {
                Ok(())
            } else {
                Err(format!(
                    "--run-result {shown}: its directory does not exist"
                ))
            }
        }
        Err(error) => Err(format!("cannot read --run-result {shown}: {error}")),
    }
}

/// Publish the whole record or none of it.
pub(super) fn write(path: &Path, result: &RunResult) -> Result<(), String> {
    let failed = |error: &dyn std::fmt::Display| {
        format!("cannot write --run-result {}: {error}", path.display())
    };
    let mut bytes = serde_json::to_vec_pretty(result).map_err(|error| failed(&error))?;
    bytes.push(b'\n');
    let mut name = path.file_name().unwrap_or_default().to_owned();
    name.push(format!(".{}.tmp", std::process::id()));
    let temporary = path.with_file_name(name);
    std::fs::write(&temporary, bytes)
        .and_then(|()| std::fs::rename(&temporary, path))
        .map_err(|error| {
            let _ = std::fs::remove_file(&temporary);
            failed(&error)
        })
}

/// A local run's record, filled in before Cargo starts and written once its
/// outcome is confirmed.
#[derive(Debug)]
pub(crate) struct LocalRecord {
    path: PathBuf,
    result: RunResult,
}

impl LocalRecord {
    pub(super) fn prepare(path: PathBuf, invocation: &Invocation, source: &Snapshot) -> Self {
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
                started_ms: 0,
                finished_ms: 0,
                waking_ms: None,
                outcome: RunOutcome::Cancelled,
                log: LogRef {
                    digest: String::new(),
                    location: String::new(),
                },
                area: None,
                outputs: Vec::new(),
                source_mode: None,
            },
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
        write(&self.path, &self.result)
    }
}

/// `rustc --version` as the command's own directory resolves it, which is also
/// the toolchain a remote run names when the checkout pins none.
pub(super) fn rustc_version() -> Option<String> {
    let rustc = std::env::var_os("RUSTC")
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "rustc".into());
    let output = crate::budget::output(Command::new(rustc).arg("--version")).ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
        .filter(|version| !version.is_empty())
}
