//! Platform runs: build or verify on a machine Barge resolves, and record
//! the result or return declared build artifacts.
//!
//! Barge resolves placement and executes remote runs; Oxide builds the request
//! and maps the result. A remote run takes no local slot or build permit.
//! Owning contract: `docs/knowledge/contracts/workflow.md`, "Platform runs".

mod artifacts;
mod command;
pub(crate) mod constraint;
mod paths;
mod record;
mod remote;
mod source;
mod submodule;
#[cfg(test)]
mod tests;
mod workspace;

pub(crate) use artifacts::{execute_build, prepare_build, BUILD_COMMAND, BUILD_PREPARE};
pub(crate) use record::LocalRecord;

use crate::cli::{self, Invocation};
use crate::removable::{self, Selected};
use crate::session_broker::{JoinedSession, SessionWatch};
use crate::store::{HostPermit, PlacementCapacity, Store};
use crate::{budget, process};
use barge::run::{
    CandidateStatus, Capabilities, DenyReason, DisplayLease, DisplayUnavailable, Fallback,
    HostCapacity, PlatformConstraint, PlatformRequirement, Resolution, RunOwner, RunRequest,
    RunSource, RunVersion, SubmoduleMode, Waiting,
};
use barge::Barge;
use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub(crate) const RUN_RESULT_ENV: &str = "OXIDE_RUN_RESULT";
/// How long one wait for a machine lasts before signals and the admission
/// window are checked again.
const WAIT_SLICE: Duration = Duration::from_millis(200);
const SESSION_ENDED: &str = "the outer Oxide session ended";

pub(super) fn refused_platform(platform: &str, reason: &str, advice: &str) -> String {
    format!("refused --platform {platform}: {reason}; {advice}")
}

/// What a verification command asked for.
#[derive(Debug)]
pub(crate) struct Selection {
    /// The requirement and the text it came from.
    platform: Option<(String, PlatformRequirement)>,
    run_result: Option<PathBuf>,
    exec: Option<command::ExecCargo>,
}

/// Local execution details carried from placement to the local runner.
#[derive(Debug)]
pub(crate) struct LocalDispatch {
    pub record: Option<Box<LocalRecord>>,
    pub reserved: Option<Box<ReservedLocal>>,
    pub display: Option<Box<HeldDisplay>>,
    pub requested_platform: Option<String>,
}

/// A host display reservation held until the local command finishes.
#[derive(Debug)]
pub(crate) struct HeldDisplay {
    barge: Barge,
    lease: DisplayLease,
    returned: bool,
}

impl HeldDisplay {
    fn new(barge: Barge, lease: DisplayLease) -> Self {
        Self {
            barge,
            lease,
            returned: false,
        }
    }

    /// Return the display reservation once the local command has stopped.
    pub(crate) fn give_back(&mut self) {
        if self.returned {
            return;
        }
        self.returned = true;
        if let Err(error) = self.barge.machine_return(self.lease.id()) {
            crate::summary::eprint_warning(&format!(
                "WARNING: could not return host display lease {}: {error}; see `barge run status`",
                self.lease.id()
            ));
        }
    }
}

impl Drop for HeldDisplay {
    fn drop(&mut self) {
        self.give_back();
    }
}

/// Where the command goes next.
#[derive(Debug)]
pub(crate) enum Dispatch {
    /// Run here, carrying any host permit or display reservation from placement.
    Local(LocalDispatch),
    /// The command is finished.
    Exit(u8),
}

pub(super) struct ReservedLocal {
    pub pool: Selected,
    pub permit: Arc<HostPermit>,
}

impl std::fmt::Debug for ReservedLocal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReservedLocal").finish_non_exhaustive()
    }
}

/// Commands whose output is needed here ignore placement flags. Exec also
/// accepts a flag for a local tool.
pub(crate) fn select(
    invocation: &Invocation,
    variable: impl Fn(&str) -> Option<OsString>,
) -> Result<Option<Selection>, String> {
    let set = |name: &str| variable(name).filter(|value| !value.is_empty());
    let requested = invocation.platform.as_deref();
    let modelled = cli::takes_platform(&invocation.command, &invocation.cargo_args);
    let remote_requested = requested.is_some_and(|value| value != "local");
    let exec = if invocation.command == "exec" && remote_requested {
        command::ExecCargo::parse(&invocation.tool, &variable)
    } else {
        None
    };
    let result_from_env = set(RUN_RESULT_ENV).map(PathBuf::from);
    if !modelled && result_from_env.is_some() {
        crate::summary::eprint_warning(&format!(
            "{RUN_RESULT_ENV} applies to {}; this command runs as usual",
            cli::PLATFORM_COMMANDS
        ));
    }
    if !modelled && exec.is_none() {
        if remote_requested {
            crate::summary::eprint_warning(&format!(
                "{} applies to {}; this command runs as usual",
                cli::PLATFORM,
                cli::PLATFORM_COMMANDS
            ));
        }
        return Ok(None);
    }
    let platform = requested
        .map(|value| {
            constraint::parse(value)
                .map(|requirement| (value, requirement))
                .map_err(|error| format!("{}: {error}", cli::PLATFORM))
        })
        .transpose()?
        .filter(|(_, requirement)| {
            requirement.platform != PlatformConstraint::Local
                || requirement.needs != Capabilities::default()
        })
        .map(|(value, requirement)| (value.to_owned(), requirement));
    let run_result = invocation
        .run_result
        .clone()
        .or(result_from_env.filter(|_| modelled))
        .map(|path| {
            std::path::absolute(&path)
                .map_err(|error| format!("cannot resolve --run-result: {error}"))
        })
        .transpose()?;
    Ok(
        (platform.is_some() || run_result.is_some()).then_some(Selection {
            platform,
            run_result,
            exec,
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
    windows: Windows,
    interrupted: &'a (dyn Fn() -> Option<i32> + Sync),
    /// Whether the outer session this command joined has ended.
    outer_ended: &'a (dyn Fn() -> bool + Sync),
    nested: bool,
    /// Open the local pool only if Barge first tries to reserve host capacity.
    /// Joined sessions use the outer session's permit route instead.
    open_pool: Option<&'a dyn Fn() -> Result<Selected, String>>,
    output_store: &'a dyn Fn() -> Result<Option<Store>, String>,
    transport: &'a dyn remote::Transport,
    /// The local release a remote run names on the machine, or why none can be named.
    local_release: &'a dyn Fn() -> Result<String, String>,
    #[cfg(test)]
    probe: Option<&'a dyn barge::run::RemoteStateProbe>,
    #[cfg(test)]
    display_lock: Option<&'a dyn barge::run::DisplayLock>,
    /// The clock the admission waits and a run's watch loop read. A test drives
    /// it from the fixture's own progress, so a window closes at a known point
    /// instead of after the host has spent some unknown time reaching it.
    clock: &'a (dyn Fn() -> Instant + Sync),
    stdout: &'a mut dyn Write,
    stderr: &'a mut dyn Write,
}

impl Host<'_> {
    fn admission_left(&self) -> Option<Duration> {
        let now = (self.clock)();
        self.windows
            .admission
            .map(|at| at.saturating_duration_since(now))
    }

    fn admission_expired(&self) -> bool {
        self.admission_left().is_some_and(|left| left.is_zero())
    }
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
    let open_pool = || removable::select(Store::open_or_create()?);
    let local_release = record::portable_release;
    let mut host = Host {
        cwd,
        environment: std::env::vars_os().collect(),
        windows: Windows::current(),
        interrupted: &process::received_signal,
        outer_ended: &outer_ended,
        nested: joined.is_some(),
        open_pool: joined.is_none().then_some(&open_pool),
        output_store: &crate::outputs::output_store,
        transport: &remote::Machines,
        local_release: &local_release,
        #[cfg(test)]
        probe: None,
        #[cfg(test)]
        display_lock: None,
        clock: &Instant::now,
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
    let can_place_build = invocation.command == "build"
        && selection
            .platform
            .as_ref()
            .is_some_and(|(_, requirement)| requirement.platform != PlatformConstraint::Local);
    if let Some(path) = selection.run_result.as_ref().filter(|_| !can_place_build) {
        record::clear(path)?;
    }
    let run_result = selection.run_result;
    let exec = selection.exec;
    // The checkout is the one holding the workspace the command names.
    let directory = command::manifest(invocation, exec.as_ref())
        .and_then(|manifest| host.cwd.join(manifest).parent().map(Path::to_path_buf))
        .unwrap_or_else(|| host.cwd.clone());
    let Some((text, requirement)) = selection.platform else {
        let record = admitted!(local_record(run_result, invocation, &directory, None));
        return Ok(Dispatch::Local(LocalDispatch {
            record,
            reserved: None,
            display: None,
            requested_platform: None,
        }));
    };
    let root = command::git_metadata_root(&host.cwd).map_or_else(|| source::root(&directory), Ok);
    let root = admitted!(root);
    let cwd = command::working_directory(&root, &host.cwd).map_err(|error| match error {
        command::BuildError::Refused { reason, advice } => {
            refused_platform(&text, &reason, &advice)
        }
        command::BuildError::Failed(error) => error,
    })?;
    // `+remote` excludes this host and its local fallback, as `remote_only` does.
    let fallback = if requirement.remote {
        Fallback::RemoteOnly
    } else {
        Fallback::LocalAllowed
    };
    let mut request = RunRequest {
        platform: requirement.platform,
        needs: requirement.needs,
        image: None,
        // A source refusal only needs local placement verification; this is
        // replaced with the snapshot before any normal placement request.
        source: RunSource {
            repo: String::new(),
            base: String::new(),
            tree: String::new(),
            bundle: None,
            archive: None,
            patch: None,
        },
        // Placement reads none of these three; a machine's command and the
        // time it has left are set once one is held, so a local placement is
        // never limited by what can be sent.
        command: Vec::new(),
        cwd,
        env: std::collections::BTreeMap::new(),
        env_place_defaults: std::collections::BTreeMap::new(),
        budget: Duration::from_millis(budget::MAX_DURATION_MS),
        fallback,
        container_project: None,
        owner: RunOwner::Checkout(root.clone()),
        outputs: Vec::new(),
        outputs_max_bytes: None,
        secrets: Vec::new(),
        // Every remote run is version 2. Its prepare argv and the command's
        // launchers are set once a machine is held, in `remote::run`.
        version: RunVersion::V2,
        prepare: None,
        command_offline: false,
        // Set from the snapshot below, once the tree is known.
        submodules: None,
    };
    let mut snapshot = match source::snapshot(&root, source::Purpose::Platform) {
        Ok(snapshot) => snapshot,
        Err(source::SnapshotError::Refused(reason)) => {
            let refusal = refused_platform(&text, &reason, "run without a platform");
            if !request.platform.matches(&constraint::host()) {
                return Err(refusal);
            }
            request.source.repo = source::repository(&root);
            let barge = account()?;
            match resolve_local_fallback(host, &barge, &request)? {
                LocalFallback::Eligible(display) => {
                    crate::summary::write_warning(
                        &mut host.stderr,
                        &format!("{reason}; running locally instead"),
                    );
                    let display = display.map(|lease| HeldDisplay::new(barge, lease));
                    if can_place_build {
                        if let Some(path) = &run_result {
                            record::clear(path)?;
                        }
                    }
                    return finish_local_dispatch(
                        run_result, invocation, &directory, text, None, display,
                    );
                }
                LocalFallback::Unavailable(_) => return Err(refusal),
            }
        }
        Err(source::SnapshotError::Failed(error)) => admitted!(Err(error)),
    };
    let artifact_plan = if can_place_build {
        Some(artifacts::Plan::select(
            invocation,
            &root,
            &host.cwd,
            &host.environment,
            &source::Tree::new(&root, &snapshot.tree),
        ))
    } else {
        None
    };
    // An invalid artifact plan rules out sending the build to a machine.
    // Ask Barge for a lease-free preview so a host placement can still
    // run the original build, including commands with no binary output.
    let barge = account()?;
    request.source.repo.clone_from(&snapshot.repo);
    request.submodules = snapshot.submodules.then_some(SubmoduleMode::Checkout);
    let artifacts = match artifact_plan {
        Some(Ok(plan)) => Some(plan),
        Some(Err(reason)) => {
            admitted!(local_build_placement(host, &barge, &request, reason));
            request.fallback = Fallback::LocalOnly;
            None
        }
        None => None,
    };
    if let (Some(artifacts), Some(path)) = (&artifacts, &run_result) {
        artifacts.check_record(path)?;
        if record::clear(path)? && paths::resolve(path).starts_with(&root) {
            // The first snapshot located the workspace for the collision
            // check. Do not send a previous result as a source change.
            snapshot = admitted!(source::snapshot(&root, source::Purpose::Platform)
                .map_err(|error| error.to_string()));
        }
    } else if can_place_build {
        if let Some(path) = &run_result {
            record::clear(path)?;
        }
    }
    request.source = RunSource {
        repo: snapshot.repo.clone(),
        base: snapshot.base.clone(),
        tree: snapshot.tree.clone(),
        bundle: None,
        archive: None,
        patch: snapshot.patch.as_ref().map(|patch| patch.path.clone()),
    };
    request.submodules = snapshot.submodules.then_some(SubmoduleMode::Checkout);
    let mut waited = None;
    let (mut resolution, reserved) = match resolve(host, &barge, &request, &mut waited)? {
        Resolved::Placed(resolution, reserved) => (resolution, reserved),
        Resolved::Interrupted(signal) => {
            return Ok(Dispatch::Exit(process::signal_exit_code(signal)))
        }
        Resolved::Expired(filtered) => {
            if let Some((reason, why)) = filtered {
                let _ = writeln!(host.stderr, "oxide: placement: {why}");
                let _ = writeln!(host.stderr, "oxide: {}", denial(&reason));
            }
            return Ok(Dispatch::Exit(crate::runner::stop_for_admission(
                budget::Lease::Released,
            )));
        }
    };
    let why = placement_why(
        resolution
            .resolution
            .as_ref()
            .expect("placement is present"),
    );
    let _ = writeln!(host.stderr, "oxide: placement: {why}");
    let waited = waited.map(|since: Instant| since.elapsed());
    if let Some(waited) = waited {
        let (capacity, ending) = match resolution
            .resolution
            .as_ref()
            .expect("placement is present")
        {
            Resolution::Remote { .. } => ("remote", "remote slot ready"),
            Resolution::LocalNative { .. } | Resolution::LocalDisplay { .. } => {
                ("placement", "host ready")
            }
            _ => ("remote", "no remote slot"),
        };
        let _ = writeln!(
            host.stderr,
            "oxide: waited {:.1}s ({capacity} capacity); {ending}",
            waited.as_secs_f64()
        );
    }
    match resolution.take() {
        Resolution::LocalNative { .. } => {
            finish_local_dispatch(run_result, invocation, &directory, text, reserved, None)
        }
        Resolution::LocalContainer { lease, .. } => {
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
        Resolution::Denied { reason, .. } => Err(format!(
            "Barge denied --platform {text}: {}. Machines and targets are Barge's: {}",
            denial(&reason),
            barge.state_dir().join("run-targets.json").display()
        )),
        Resolution::Remote { lease, .. } => {
            let run = remote::Run {
                invocation,
                exec: exec.as_ref(),
                root: &root,
                run_result: run_result.as_deref(),
                requested_platform: &text,
                started,
                waited,
                artifacts: artifacts.as_ref(),
            };
            match remote::run(host, &barge, lease, &mut request, &run)? {
                remote::Ended::Exit(code) => Ok(Dispatch::Exit(code)),
                remote::Ended::FallBack(display) => {
                    // Construct the RAII display guard before `local_record` so any
                    // error or admission expiry returns the host display lease.
                    let held_display = display.map(|lease| HeldDisplay::new(barge, lease));
                    finish_local_dispatch(
                        run_result,
                        invocation,
                        &directory,
                        text,
                        None,
                        held_display,
                    )
                }
            }
        }
        Resolution::LocalDisplay { lease, .. } => {
            let held_display = HeldDisplay::new(barge, lease);
            finish_local_dispatch(
                run_result,
                invocation,
                &directory,
                text,
                None,
                Some(held_display),
            )
        }
        _ => Err(format!(
            "--platform {text} resolved to a placement this Oxide does not know"
        )),
    }
}

fn local_build_placement(
    host: &Host<'_>,
    barge: &Barge,
    request: &RunRequest,
    refusal: String,
) -> Result<(), String> {
    use barge::run::RunPreview;

    if request.fallback == Fallback::RemoteOnly || !request.platform.matches(&constraint::host()) {
        return Err(refusal);
    }
    let placement = preview(host, barge, request)
        .map_err(|error| format!("Barge could not preview the platform: {error}"))?;
    match placement {
        RunPreview::LocalNative { .. } | RunPreview::LocalDisplay { .. } => Ok(()),
        _ => Err(refusal),
    }
}

fn preview(
    host: &Host<'_>,
    barge: &Barge,
    request: &RunRequest,
) -> barge::Result<barge::run::RunPreview> {
    #[cfg(test)]
    {
        if let Some(lock) = host.display_lock {
            return barge.run_preview_with(
                request,
                lock,
                host.probe.unwrap_or(&barge::run::NoRemoteStateProbe),
            );
        }
        if let Some(probe) = host.probe {
            return barge.run_preview_with_probe(request, probe);
        }
    }
    #[cfg(not(test))]
    let _ = host;
    barge_machine::run_preview(barge, request)
}

fn finish_local_dispatch(
    run_result: Option<PathBuf>,
    invocation: &Invocation,
    directory: &Path,
    text: String,
    reserved: Option<Box<ReservedLocal>>,
    display: Option<HeldDisplay>,
) -> Result<Dispatch, String> {
    let record = admitted!(local_record(run_result, invocation, directory, Some(&text)));
    Ok(Dispatch::Local(LocalDispatch {
        record,
        reserved,
        display: display.map(Box::new),
        requested_platform: Some(text),
    }))
}

enum LocalFallback {
    Eligible(Option<DisplayLease>),
    Unavailable(Option<String>),
}

/// Verify through Barge whether the host satisfies both platform and capability
/// needs (and acquire any required display lease) before falling back locally.
fn resolve_local_fallback(
    host: &Host<'_>,
    barge: &Barge,
    request: &RunRequest,
) -> Result<LocalFallback, String> {
    // A `+remote` run never falls back to this host, even when it matches.
    if request.fallback == Fallback::RemoteOnly || !request.platform.matches(&constraint::host()) {
        return Ok(LocalFallback::Unavailable(None));
    }
    let fallback_request = RunRequest {
        fallback: Fallback::LocalOnly,
        ..request.clone()
    };
    #[cfg(test)]
    let display_lock = host.display_lock;
    #[cfg(not(test))]
    let display_lock = {
        let _ = host;
        None
    };
    let resolution = resolve_slice(
        barge,
        &fallback_request,
        Duration::ZERO,
        &mut |_| {},
        None,
        None,
        display_lock,
    )
    .map_err(|error| format!("Barge could not verify local fallback: {error}"))?;
    match resolution {
        Resolution::LocalNative { .. } => Ok(LocalFallback::Eligible(None)),
        Resolution::LocalDisplay { lease, .. } => Ok(LocalFallback::Eligible(Some(lease))),
        Resolution::LocalContainer { lease, .. } => {
            let _ = barge.container_return(lease.id());
            Ok(LocalFallback::Unavailable(Some(format!(
                "local fallback resolves to container profile {}, which Oxide does not support",
                lease.profile()
            ))))
        }
        Resolution::Denied { reason, .. } => Ok(LocalFallback::Unavailable(Some(denial(&reason)))),
        _ => Ok(LocalFallback::Unavailable(None)),
    }
}

fn local_record(
    path: Option<PathBuf>,
    invocation: &Invocation,
    directory: &Path,
    requested_platform: Option<&str>,
) -> Result<Option<Box<LocalRecord>>, String> {
    path.map(|path| {
        let root = source::root(directory)?;
        let snapshot =
            source::snapshot(&root, source::Purpose::Record).map_err(|error| error.to_string())?;
        Ok(Box::new(LocalRecord::prepare(
            path,
            invocation,
            &snapshot,
            requested_platform,
        )))
    })
    .transpose()
}

/// Include any skipped candidate notes (such as unreadable `run-targets.json`
/// entries) on the `oxide: placement:` line without duplicating notes Barge
/// already formatted in `why()`.
fn placement_why(resolution: &Resolution) -> String {
    let why = resolution.why();
    let extra: Vec<String> = resolution
        .candidates()
        .iter()
        .filter(|candidate| candidate.status == CandidateStatus::Skipped)
        .filter_map(|candidate| {
            let skipped = format!("{} skipped ({})", candidate.target, candidate.note);
            let filtered = format!("{}: {}", candidate.target, candidate.note);
            (!why.contains(&skipped) && !why.contains(&filtered)).then_some(skipped)
        })
        .collect();
    if extra.is_empty() {
        why.to_owned()
    } else {
        format!("{why}; {}", extra.join(", "))
    }
}

/// Owns a placement until its lease has been handed to the execution guard.
struct GuardedResolution {
    barge: Barge,
    resolution: Option<Resolution>,
}

impl GuardedResolution {
    fn new(barge: &Barge, resolution: Resolution) -> Self {
        Self {
            barge: barge.clone(),
            resolution: Some(resolution),
        }
    }

    fn take(&mut self) -> Resolution {
        self.resolution
            .take()
            .expect("placement is present until handoff")
    }
}

impl Drop for GuardedResolution {
    fn drop(&mut self) {
        let returned = match self.resolution.as_ref() {
            Some(Resolution::Remote { lease, .. }) => {
                Some((lease.id(), self.barge.machine_return(lease.id())))
            }
            Some(Resolution::LocalDisplay { lease, .. }) => {
                Some((lease.id(), self.barge.machine_return(lease.id())))
            }
            Some(Resolution::LocalContainer { lease, .. }) => {
                Some((lease.id(), self.barge.container_return(lease.id())))
            }
            _ => None,
        };
        if let Some((id, Err(error))) = returned {
            eprintln!("oxide: WARNING: could not return placement lease {id}: {error}; see `barge run status`");
        }
    }
}

enum Resolved {
    Placed(Box<GuardedResolution>, Option<Box<ReservedLocal>>),
    Interrupted(i32),
    /// The admission window closed while waiting for a machine.
    Expired(Option<(DenyReason, String)>),
}

/// Ask Barge in cancellable slices. The same Oxide waiter lives across slices,
/// and a slice's unreserved host floor leaves the combined wait in progress.
fn resolve(
    host: &mut Host<'_>,
    barge: &Barge,
    request: &RunRequest,
    waited: &mut Option<Instant>,
) -> Result<Resolved, String> {
    let mut capacity = PlacementCapacity::default();
    let mut pool = None;
    let open_pool = host.open_pool.filter(|_| {
        request.fallback == Fallback::LocalAllowed
            && request.platform != PlatformConstraint::Local
            && !request.needs.display
            && request.needs.labels.is_empty()
            && !request.needs.gpu
            && request.needs.min_vram_bytes.unwrap_or_default() == 0
            && request.platform.matches(&constraint::host())
    });
    // The first probe can choose a remote without opening any local pool.
    let mut first = open_pool.is_some();
    let mut filtered = None;
    let mut shown: Option<Waiting> = None;
    let mut shown_filtered: Option<String> = None;
    loop {
        if let Some(signal) = (host.interrupted)() {
            return Ok(Resolved::Interrupted(signal));
        }
        if (host.outer_ended)() {
            return Err(format!("{SESSION_ENDED} while waiting for a machine"));
        }
        let left = host.admission_left();
        if left.is_some_and(|left| left.is_zero()) {
            return Ok(Resolved::Expired(filtered));
        }
        let slice = if std::mem::take(&mut first) {
            Duration::ZERO
        } else {
            left.map_or(WAIT_SLICE, |left| left.min(WAIT_SLICE))
        };
        let gate = open_pool.map(|_| &capacity as &dyn HostCapacity);
        #[cfg(test)]
        let probe = host.probe;
        #[cfg(not(test))]
        let probe = None;
        #[cfg(test)]
        let display_lock = host.display_lock;
        #[cfg(not(test))]
        let display_lock = None;
        let poll_started = Instant::now();
        let mut progress = |waiting: Waiting| {
            waited.get_or_insert_with(Instant::now);
            if shown.as_ref() != Some(&waiting) {
                let target = &waiting.machine_or_profile;
                let reason = if target == "host" {
                    "host capacity".to_owned()
                } else {
                    format!("remote capacity on {target}")
                };
                let _ = writeln!(
                    host.stderr,
                    "oxide: waiting for {reason} (position {}); Ctrl-C cancels",
                    waiting.position
                );
                shown = Some(waiting);
            }
        };
        let resolution = resolve_slice(
            barge,
            request,
            slice,
            &mut progress,
            gate,
            probe,
            display_lock,
        )
        .map_err(|error| format!("Barge could not resolve the platform: {error}"))?;
        let mut guarded = GuardedResolution::new(barge, resolution);
        let resolution = guarded.resolution.as_mut().expect("placement is present");
        let expired_why = placement_why(resolution);
        match resolution {
            Resolution::Denied {
                reason: DenyReason::MachinesFull,
                ..
            } => {
                filtered = None;
                continue;
            }
            Resolution::Denied {
                reason: DenyReason::MachinesFiltered { detail },
                ..
            } if request.fallback == Fallback::LocalAllowed => {
                // Like a full slot, a live filter can clear on the next poll.
                // Barge reports no queue position for a filtered-only wait, so
                // name each candidate machine and why it doesn't qualify yet,
                // using the detail Oxide also reports on expiry. Reprint only
                // when the reasons change.
                waited.get_or_insert(poll_started);
                if shown_filtered.as_ref() != Some(detail) {
                    if detail.is_empty() {
                        let _ = writeln!(
                            host.stderr,
                            "oxide: waiting for a remote machine to qualify; Ctrl-C cancels"
                        );
                    } else {
                        let _ = writeln!(
                            host.stderr,
                            "oxide: waiting for a remote machine to qualify ({detail}); Ctrl-C cancels"
                        );
                    }
                    shown_filtered = Some(detail.clone());
                    shown = None;
                }
                filtered = Some((
                    DenyReason::MachinesFiltered {
                        detail: detail.clone(),
                    },
                    expired_why,
                ));
                continue;
            }
            Resolution::LocalNative { reservation, .. } => {
                // Barge may grant on its last poll. Honor Oxide's deadline
                // and cancellation before handing a reservation to storage.
                if let Some(signal) = (host.interrupted)() {
                    return Ok(Resolved::Interrupted(signal));
                }
                if host.admission_expired() {
                    return Ok(Resolved::Expired(None));
                }
                if (host.outer_ended)() {
                    return Err(format!("{SESSION_ENDED} while waiting for placement"));
                }
                if let Some(reservation) = reservation.take() {
                    let selected = pool.ok_or("the platform host pool was lost")?;
                    let permit = capacity.adopt(reservation)?;
                    return Ok(Resolved::Placed(
                        Box::new(guarded),
                        Some(Box::new(ReservedLocal {
                            pool: selected,
                            permit,
                        })),
                    ));
                }
                if let Some(open) = open_pool {
                    if let Some(error) = capacity.take_error() {
                        return Err(error);
                    }
                    let prepared = if capacity.requested_pool() {
                        open().map(Some)
                    } else {
                        capacity.recover().map(|()| None)
                    };
                    match prepared {
                        Ok(Some(selected)) => {
                            capacity.set_store(selected.store.clone());
                            pool = Some(selected);
                        }
                        Ok(None) => {}
                        Err(_) if host.admission_expired() => {
                            return Ok(Resolved::Expired(None));
                        }
                        Err(error) => return Err(error),
                    }
                    continue;
                }
            }
            _ => {}
        }
        return Ok(Resolved::Placed(Box::new(guarded), None));
    }
}

fn resolve_slice(
    barge: &Barge,
    request: &RunRequest,
    slice: Duration,
    progress: &mut dyn FnMut(Waiting),
    capacity: Option<&dyn HostCapacity>,
    probe: Option<&dyn barge::run::RemoteStateProbe>,
    display_lock: Option<&dyn barge::run::DisplayLock>,
) -> barge::Result<Resolution> {
    #[cfg(test)]
    if let Some(lock) = display_lock {
        return barge.run_resolve_with(
            request,
            Some(slice),
            progress,
            lock,
            probe.unwrap_or(&barge::run::NoRemoteStateProbe),
        );
    }
    #[cfg(not(test))]
    let _ = display_lock;
    if let Some(probe) = probe {
        return barge.run_resolve_with_capacity(request, Some(slice), progress, probe, capacity);
    }
    barge_machine::run_resolve_with_capacity(barge, request, Some(slice), progress, capacity)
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
        DenyReason::MachinesFiltered { detail } => {
            format!("matching remote machines were filtered ({detail})")
        }
        DenyReason::ProfileFull {
            profile,
            active,
            max,
        } => format!("profile {profile} is full ({active}/{max} slots)"),
    }
}
