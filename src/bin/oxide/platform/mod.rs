//! Platform runs (oxide#384): a command that only verifies may run on a
//! machine Barge resolves, and may record its result.
//!
//! Barge resolves placement and executes remote runs; Oxide builds the request
//! and maps the result. A remote run takes no local slot or build permit.
//! Owning contract: `docs/knowledge/contracts/workflow.md`, "Platform runs".

mod command;
pub(crate) mod constraint;
mod paths;
mod record;
mod remote;
mod source;
#[cfg(test)]
mod tests;

pub(crate) use record::LocalRecord;

use crate::cli::{self, Invocation};
use crate::session_broker::{JoinedSession, SessionWatch};
use crate::{budget, process, wrapper};
use barge::run::{
    Capabilities, DenyReason, DisplayUnavailable, Fallback, PlatformConstraint, Resolution,
    RunOwner, RunRequest, RunSource, Waiting,
};
use barge::Barge;
use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const PLATFORM_ENV: &str = "OXIDE_PLATFORM";
pub(crate) const RUN_RESULT_ENV: &str = "OXIDE_RUN_RESULT";
/// How long one wait for a machine lasts before signals and the admission
/// window are checked again.
const WAIT_SLICE: Duration = Duration::from_millis(200);
const SESSION_ENDED: &str = "the outer Oxide session ended";

/// What a verification command asked for.
#[derive(Debug)]
pub(crate) struct Selection {
    /// The constraint and the text it came from.
    platform: Option<(String, PlatformConstraint)>,
    run_result: Option<PathBuf>,
}

/// Where the command goes next.
#[derive(Debug)]
pub(crate) enum Dispatch {
    /// Run here exactly as usual, recording the result if one was asked for.
    Local(Option<Box<LocalRecord>>),
    /// The command is finished.
    Exit(u8),
}

/// The flags win over the environment. On a command whose output is needed
/// here the flags were already refused by name, and the variables are ignored.
pub(crate) fn select(
    invocation: &Invocation,
    variable: impl Fn(&str) -> Option<OsString>,
) -> Result<Option<Selection>, String> {
    let set = |name: &str| variable(name).filter(|value| !value.is_empty());
    if !cli::verifies(&invocation.command, &invocation.cargo_args) {
        for name in [PLATFORM_ENV, RUN_RESULT_ENV] {
            if set(name).is_some() {
                eprintln!(
                    "oxide: {name} applies to {}; this command runs as usual",
                    cli::PLATFORM_COMMANDS
                );
            }
        }
        return Ok(None);
    }
    let requested = match &invocation.platform {
        Some(value) => Some((cli::PLATFORM, value.clone())),
        None => set(PLATFORM_ENV)
            .map(|value| {
                value
                    .into_string()
                    .map(|value| (PLATFORM_ENV, value))
                    .map_err(|_| format!("{PLATFORM_ENV} must be valid UTF-8"))
            })
            .transpose()?,
    };
    let platform = requested
        .map(|(source, value)| {
            constraint::parse(&value)
                .map(|constraint| (value, constraint))
                .map_err(|error| format!("{source}: {error}"))
        })
        .transpose()?;
    let run_result = invocation
        .run_result
        .clone()
        .or_else(|| set(RUN_RESULT_ENV).map(PathBuf::from))
        .map(|path| {
            std::path::absolute(&path)
                .map_err(|error| format!("cannot resolve --run-result: {error}"))
        })
        .transpose()?;
    Ok(
        (platform.is_some() || run_result.is_some()).then_some(Selection {
            platform,
            run_result,
        }),
    )
}

/// The command's time limits as placement starts.
#[derive(Clone, Copy, Debug, Default)]
struct Windows {
    /// When admission closes; an inherited deadline already caps it.
    admission: Option<Instant>,
    /// The command's own execution budget, which starts with the command.
    execution: Option<Duration>,
    /// An outer command's absolute deadline, which nothing restarts.
    inherited: Option<Instant>,
}

impl Windows {
    fn current() -> Self {
        Self {
            admission: budget::admission_deadline(),
            execution: budget::execution_option(),
            inherited: budget::outer_deadline(),
        }
    }
}

/// The caller's side of a platform run, injectable for tests.
struct Host<'a> {
    /// The canonical working directory.
    cwd: PathBuf,
    environment: Vec<(OsString, OsString)>,
    bypass_wrapper: bool,
    windows: Windows,
    interrupted: &'a (dyn Fn() -> Option<i32> + Sync),
    /// Whether the outer session this command joined has ended.
    outer_ended: &'a (dyn Fn() -> bool + Sync),
    /// `None` in a build without the `remote-runs` feature.
    transport: Option<&'a dyn remote::Transport>,
    stdout: &'a mut dyn Write,
    stderr: &'a mut dyn Write,
}

/// Resolve and, for a machine, run a verification command.
pub(crate) fn run(
    invocation: &Invocation,
    selection: Selection,
    joined: Option<&JoinedSession>,
) -> Result<Dispatch, String> {
    let cwd = std::env::current_dir()
        .and_then(std::fs::canonicalize)
        .map_err(|error| format!("cannot read the current directory: {error}"))?;
    let watch = joined.map(JoinedSession::watch).transpose()?;
    let outer_ended = || watch.as_ref().is_some_and(SessionWatch::ended);
    let mut host = Host {
        cwd,
        environment: std::env::vars_os().collect(),
        bypass_wrapper: wrapper::Policy::from_env().bypasses(),
        windows: Windows::current(),
        interrupted: &process::received_signal,
        outer_ended: &outer_ended,
        transport: remote::transport(),
        stdout: &mut std::io::stdout(),
        stderr: &mut std::io::stderr(),
    };
    dispatch(&mut host, invocation, selection, || {
        Barge::open().map_err(|error| format!("cannot open Barge's account: {error}"))
    })
}

/// A preparation step stopped by the admission window is the admission
/// deadline, never an internal error.
macro_rules! admitted {
    ($step:expr) => {
        match $step {
            Ok(value) => value,
            Err(error) => {
                if budget::admission_expired() {
                    return Ok(Dispatch::Exit(crate::runner::stop_for_admission(
                        budget::Lease::Released,
                    )));
                }
                return Err(error);
            }
        }
    };
}

fn dispatch(
    host: &mut Host<'_>,
    invocation: &Invocation,
    selection: Selection,
    account: impl FnOnce() -> Result<Barge, String>,
) -> Result<Dispatch, String> {
    let started = Instant::now();
    if let Some(path) = &selection.run_result {
        record::clear(path)?;
    }
    // The checkout is the one holding the workspace the command names.
    let directory = invocation
        .manifest_path
        .clone()
        .or_else(|| paths::short_manifest(&invocation.command, &invocation.cargo_args))
        .and_then(|manifest| host.cwd.join(manifest).parent().map(Path::to_path_buf))
        .unwrap_or_else(|| host.cwd.clone());
    let Some((text, constraint)) = selection.platform else {
        let record = admitted!(local_record(selection.run_result, invocation, &directory));
        return Ok(Dispatch::Local(record));
    };
    let root = admitted!(source::root(&directory));
    let snapshot = admitted!(source::snapshot(&root, source::Purpose::Platform));
    let barge = account()?;
    let mut request = RunRequest {
        platform: constraint,
        needs: Capabilities::default(),
        source: RunSource {
            repo: snapshot.repo.clone(),
            base: snapshot.base.clone(),
            tree: snapshot.tree.clone(),
            bundle: None,
            patch: snapshot.patch.as_ref().map(|patch| patch.path.clone()),
        },
        // Placement reads none of these three; a machine's command and the
        // time it has left are set once one is held, so a local placement is
        // never limited by what can be sent.
        command: Vec::new(),
        env: Default::default(),
        budget: Duration::from_millis(budget::MAX_DURATION_MS),
        fallback: Fallback::LocalAllowed,
        container_project: None,
        owner: RunOwner::Checkout(root.clone()),
        outputs: Vec::new(),
        outputs_max_bytes: None,
    };
    let mut waited = None;
    let resolution = match resolve(host, &barge, &mut request, &mut waited)? {
        Resolved::Placed(resolution) => resolution,
        Resolved::Interrupted(signal) => {
            return Ok(Dispatch::Exit(process::signal_exit_code(signal)))
        }
        Resolved::Expired => {
            return Ok(Dispatch::Exit(crate::runner::stop_for_admission(
                budget::Lease::Released,
            )))
        }
    };
    let waited = waited.map(|since: Instant| since.elapsed());
    if let Some(waited) = waited {
        let ending = match &resolution {
            Resolution::Remote { .. } => "remote slot ready",
            _ => "no remote slot",
        };
        let _ = writeln!(
            host.stderr,
            "oxide: waited {:.1}s (remote capacity); {ending}",
            waited.as_secs_f64()
        );
    }
    match resolution {
        Resolution::LocalNative => {
            let record = admitted!(local_record(selection.run_result, invocation, &directory));
            Ok(Dispatch::Local(record))
        }
        Resolution::LocalContainer { lease } => {
            barge.container_return(lease.id()).map_err(|error| {
                format!(
                    "--platform {text} resolved to a local container, which Oxide does not support, and returning lease {} failed: {error}",
                    lease.id()
                )
            })?;
            Err(format!(
                "--platform {text} resolves to the local container profile {}; Oxide does not run in containers yet. Name a platform this host or a Barge machine provides",
                lease.profile()
            ))
        }
        Resolution::Denied { reason } => Err(format!(
            "Barge denied --platform {text}: {}. Machines and targets are Barge's: {}",
            denial(&reason),
            barge.state_dir().join("run-targets.json").display()
        )),
        Resolution::Remote { lease } => {
            let run = remote::Run {
                invocation,
                root: &root,
                run_result: selection.run_result.as_deref(),
                started,
                waited,
            };
            match remote::run(host, &barge, lease, &mut request, &run)? {
                remote::Ended::Exit(code) => Ok(Dispatch::Exit(code)),
                remote::Ended::FallBack => {
                    // The local run reads the files as they are now.
                    let record =
                        admitted!(local_record(selection.run_result, invocation, &directory));
                    Ok(Dispatch::Local(record))
                }
            }
        }
        Resolution::LocalDisplay { lease } => {
            let _ = barge.machine_return(lease.id());
            Err(format!(
                "--platform {text} resolved to a display, which no command asks for"
            ))
        }
        _ => Err(format!(
            "--platform {text} resolved to a placement this Oxide does not know"
        )),
    }
}

fn local_record(
    path: Option<PathBuf>,
    invocation: &Invocation,
    directory: &Path,
) -> Result<Option<Box<LocalRecord>>, String> {
    path.map(|path| {
        let root = source::root(directory)?;
        let snapshot = source::snapshot(&root, source::Purpose::Record)?;
        Ok(Box::new(LocalRecord::prepare(path, invocation, &snapshot)))
    })
    .transpose()
}

enum Resolved {
    Placed(Resolution),
    Interrupted(i32),
    /// The admission window closed while waiting for a machine.
    Expired,
}

/// Ask Barge for a placement, waiting for a full machine as long as the
/// admission window allows. Barge's wait cannot be cancelled, so it is asked
/// for in short slices, remote only; every other answer is then decided with
/// local placement allowed.
fn resolve(
    host: &mut Host<'_>,
    barge: &Barge,
    request: &mut RunRequest,
    waited: &mut Option<Instant>,
) -> Result<Resolved, String> {
    let failed = |error: barge::Error| format!("Barge could not resolve the platform: {error}");
    let stderr = &mut host.stderr;
    let mut shown: Option<Waiting> = None;
    let mut progress = |waiting: Waiting| {
        waited.get_or_insert_with(Instant::now);
        if shown.as_ref() != Some(&waiting) {
            let _ = writeln!(
                stderr,
                "oxide: waiting for remote capacity on {} (position {}); Ctrl-C cancels",
                waiting.machine_or_profile, waiting.position
            );
            shown = Some(waiting);
        }
    };
    loop {
        if let Some(signal) = (host.interrupted)() {
            return Ok(Resolved::Interrupted(signal));
        }
        if (host.outer_ended)() {
            return Err(format!("{SESSION_ENDED} while waiting for a machine"));
        }
        let left = host
            .windows
            .admission
            .map(|deadline| deadline.saturating_duration_since(Instant::now()));
        if left.is_some_and(|left| left.is_zero()) {
            return Ok(Resolved::Expired);
        }
        request.fallback = Fallback::RemoteOnly;
        let slice = left.map_or(WAIT_SLICE, |left| left.min(WAIT_SLICE));
        match barge
            .run_resolve(request, Some(slice), &mut progress)
            .map_err(failed)?
        {
            resolution @ Resolution::Remote { .. } => {
                request.fallback = Fallback::LocalAllowed;
                return Ok(Resolved::Placed(resolution));
            }
            Resolution::Denied {
                reason: DenyReason::MachinesFull,
            } => continue,
            _ => {}
        }
        request.fallback = Fallback::LocalAllowed;
        match barge
            .run_resolve(request, None, &mut progress)
            .map_err(failed)?
        {
            Resolution::Denied {
                reason: DenyReason::MachinesFull,
            } => continue,
            resolution => return Ok(Resolved::Placed(resolution)),
        }
    }
}

fn denial(reason: &DenyReason) -> String {
    match reason {
        DenyReason::NoDisplayAvailable { detail } => match detail {
            DisplayUnavailable::HostLocked => "no display available (host locked)",
            DisplayUnavailable::HostBusy => "no display available (host busy)",
            DisplayUnavailable::NoDisplayTarget => "no display available (no display target)",
        }
        .to_owned(),
        DenyReason::NoMatchingPlatform => "no matching platform".to_owned(),
        DenyReason::UnmetCapability => "unmet capability".to_owned(),
        DenyReason::FallbackForbidden => "local fallback forbidden".to_owned(),
        DenyReason::MachinesFull => "matching remote machines are full".to_owned(),
        DenyReason::MachinesHeld => "matching remote machines are held".to_owned(),
        DenyReason::ProfileFull {
            profile,
            active,
            max,
        } => format!("profile {profile} is full ({active}/{max} slots)"),
    }
}
