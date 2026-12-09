//! A run on a leased machine: stream its output, cancel it, return the lease
//! and map its outcome to this command's exit code.

use super::command::{self, Caller};
use super::{artifacts, constraint, record, source, Host, SESSION_ENDED};
use crate::budget;
use crate::cli::Invocation;
use barge::run::{LogRef, MachineLease, RunOutcome, RunRequest, RunResult, RunStage};
use barge::Barge;
use sha2::{Digest, Sha256};
use std::io::Write;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::ExitStatus;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, OnceLock};
use std::time::{Duration, Instant};

/// The machine failed before giving a result and this host cannot stand in.
pub(super) const EXIT_INFRASTRUCTURE: u8 = 75;
/// The command may have run and its result is unknown.
pub(super) const EXIT_UNCONFIRMED: u8 = 76;
const EXIT_CANCELLED: u8 = 130;
const WATCH: Duration = Duration::from_millis(50);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Pipe {
    Stdout,
    Stderr,
}

/// Live progress of a remote run.
#[derive(Debug)]
pub(super) enum Event<'a> {
    Stage(RunStage),
    Output(Pipe, &'a [u8]),
}

/// The calls into `barge-machine`, which offers no fake transport of its own.
/// Every Oxide run can be cancelled, so the uncancellable `run_remote` has no
/// caller.
pub(super) trait Transport {
    /// An error means the command may have run and its result is unknown.
    fn run_remote_with_cancel(
        &self,
        lease: &MachineLease,
        request: &RunRequest,
        events: &mut dyn FnMut(Event<'_>),
        cancelled: &AtomicBool,
    ) -> Result<RunResult, String>;

    fn fetch_log(&self, log: &LogRef) -> Result<Vec<u8>, String>;

    fn fetch_output(
        &self,
        log: &LogRef,
        path: &str,
        destination: &Path,
    ) -> Result<barge_machine::FetchedOutput, String>;
}

pub(super) struct Machines;

impl Transport for Machines {
    fn run_remote_with_cancel(
        &self,
        lease: &MachineLease,
        request: &RunRequest,
        events: &mut dyn FnMut(Event<'_>),
        cancelled: &AtomicBool,
    ) -> Result<RunResult, String> {
        use barge_machine::{RunEvent, RunOutputStream};
        barge_machine::run_remote_with_cancel(
            lease,
            request,
            &mut |event| match event {
                RunEvent::Stage(stage) => events(Event::Stage(stage)),
                RunEvent::Output { stream, data } => {
                    let pipe = match stream {
                        RunOutputStream::Stdout => Some(Pipe::Stdout),
                        RunOutputStream::Stderr => Some(Pipe::Stderr),
                        RunOutputStream::Unknown => None,
                    };
                    if let Some(pipe) = pipe {
                        events(Event::Output(pipe, &data));
                    }
                }
                _ => {}
            },
            cancelled,
        )
        .map_err(|error| error.to_string())
    }

    fn fetch_log(&self, log: &LogRef) -> Result<Vec<u8>, String> {
        barge_machine::fetch_log(log).map_err(|error| error.to_string())
    }

    fn fetch_output(
        &self,
        log: &LogRef,
        path: &str,
        destination: &Path,
    ) -> Result<barge_machine::FetchedOutput, String> {
        barge_machine::fetch_output(log, barge_machine::OutputSelector::Path(path), destination)
            .map_err(|error| error.to_string())
    }
}

/// What this command asked for.
#[allow(
    clippy::struct_field_names,
    reason = "run_result matches the CLI option and identifies the result destination"
)]
pub(super) struct Run<'a> {
    pub(super) invocation: &'a Invocation,
    pub(super) exec: Option<&'a command::ExecCargo>,
    pub(super) root: &'a Path,
    pub(super) run_result: Option<&'a Path>,
    pub(super) requested_platform: &'a str,
    pub(super) started: Instant,
    /// Time spent waiting for a machine.
    pub(super) waited: Option<Duration>,
    pub(super) artifacts: Option<&'a artifacts::Plan>,
}

pub(super) enum Ended {
    Exit(u8),
    /// The machine failed and this host qualifies to stand in, carrying a
    /// display reservation when the request needs a display.
    FallBack(Option<barge::run::DisplayLease>),
}

/// A machine lease that goes back on every path, including a panic.
struct Held<'a> {
    barge: &'a Barge,
    lease: MachineLease,
    returned: bool,
}

impl Held<'_> {
    /// Return the slot now and report what became of it.
    fn give_back(&mut self) -> budget::Lease {
        if self.returned {
            return budget::Lease::Released;
        }
        self.returned = true;
        match self.barge.machine_return(self.lease.id()) {
            Ok(()) => budget::Lease::Released,
            Err(error) => {
                crate::summary::eprint_warning(&format!(
                    "WARNING: could not return machine lease {} on {}: {error}; see `barge run status`",
                    self.lease.id(),
                    self.lease.machine()
                ));
                budget::Lease::Held
            }
        }
    }
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        self.give_back();
    }
}

/// Why Oxide cancelled a run.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Stop {
    /// The outer command's deadline passed.
    Deadline,
    Signal,
    SessionEnded,
    /// The admission window closed before the command started.
    Admission,
}

/// What was observed while the machine worked.
struct Observed {
    /// When the command was first seen running.
    running: Option<Instant>,
    stop: Option<Stop>,
    streamed: Sha256,
    streamed_bytes: usize,
}

pub(super) fn run(
    host: &mut Host<'_>,
    barge: &Barge,
    lease: MachineLease,
    request: &mut RunRequest,
    run: &Run<'_>,
) -> Result<Ended, String> {
    let mut held = Held {
        barge,
        lease,
        returned: false,
    };
    let machine = held.lease.machine().to_owned();
    let slot = held.lease.slot();
    let platform = constraint::shown(held.lease.platform());
    let platform = if run.requested_platform == platform {
        platform
    } else {
        format!("{platform} ({})", run.requested_platform)
    };
    let transport = host.transport;
    let uploaded = source::Tree::new(run.root, &request.source.tree);
    let command = match command::build(
        run.invocation,
        run.exec,
        &Caller {
            root: run.root,
            cwd: &host.cwd,
            environment: &host.environment,
            release: host.local_release,
            uploaded: &uploaded,
        },
    ) {
        Ok(command) => command,
        Err(command::BuildError::Refused { reason, advice }) => {
            match super::resolve_local_fallback(host, barge, request)? {
                super::LocalFallback::Eligible(display) => {
                    held.give_back();
                    crate::summary::write_warning(
                        &mut host.stderr,
                        &format!("{reason}; running locally instead"),
                    );
                    return Ok(Ended::FallBack(display));
                }
                super::LocalFallback::Unavailable(_) => {
                    return Err(super::refused_platform(
                        run.requested_platform,
                        &reason,
                        &advice,
                    ))
                }
            }
        }
        Err(command::BuildError::Failed(error)) => return Err(error),
    };
    if let Some(note) = &command.note {
        let _ = writeln!(host.stderr, "oxide: {note}");
    }
    if let Some(artifacts) = run.artifacts {
        artifacts.launch(command, request)?;
    } else {
        request.command = command.argv;
        request.prepare = Some(command::launch_prepare(&command.prepare));
        request.env = command.env;
    }
    let requested = request.env.get("RUSTUP_TOOLCHAIN").cloned();
    // Taken now: preparing and waiting have already used part of an inherited
    // deadline, and the machine must not get that part again.
    let windows = host.windows;
    let now = Instant::now();
    let passed = |deadline: Option<Instant>| deadline.is_some_and(|deadline| now >= deadline);
    if passed(windows.admission) || passed(windows.inherited) {
        let lease = held.give_back();
        return Ok(Ended::Exit(crate::runner::stop_for_admission(lease)));
    }
    let inherited = windows
        .inherited
        .map(|deadline| deadline.saturating_duration_since(now));
    request.budget = windows
        .execution
        .into_iter()
        .chain(inherited)
        .min()
        .unwrap_or(Duration::from_millis(budget::MAX_DURATION_MS))
        .max(Duration::from_millis(1));

    let (result, observed) = watched(host, transport, &held.lease, request, &machine);
    let lease_state = held.give_back();

    let mut result = match result {
        Ok(result) => result,
        Err(error) => {
            crate::summary::write_error(
                &mut host.stderr,
                &format!(
                    "the result of the remote run on {machine} (tree {}) is unconfirmed: {error}",
                    short(&request.source.tree)
                ),
            );
            crate::summary::write_warning(
                &mut host.stderr,
                "check `barge run status` before running it again; Oxide does not repeat the command",
            );
            if let Some(started) = observed.running {
                budget::arm_execution(started, budget::Phase::PrimaryCargo);
            }
            budget::finished(
                budget::Outcome::UnconfirmedClosure,
                None,
                observed.running,
                budget::Drain::Gapped,
                lease_state,
                EXIT_UNCONFIRMED,
            );
            return Ok(Ended::Exit(EXIT_UNCONFIRMED));
        }
    };
    complete_output(host, transport, &result, &observed, &machine);

    let signalled = (host.interrupted)().is_some();
    let prestart = prestart(&result);
    let not_ready = run.artifacts.is_some()
        && result.failed_stage == Some(RunStage::Preparing)
        && result.outcome
            == (RunOutcome::Exited {
                code: i32::from(artifacts::NOT_READY),
            });
    if not_ready {
        crate::summary::write_error(
            &mut host.stderr,
            &format!("build readiness refused on {machine}"),
        );
        result.outcome = RunOutcome::Exited { code: 1 };
    } else if let Some((stage, reason)) = &prestart {
        let still_wanted = observed.stop.is_none()
            && !signalled
            && !(host.outer_ended)()
            && windows
                .inherited
                .is_none_or(|deadline| Instant::now() < deadline);
        let fallback = if still_wanted {
            super::resolve_local_fallback(host, barge, request)?
        } else {
            super::LocalFallback::Unavailable(None)
        };
        let (display, unavailable) = match fallback {
            super::LocalFallback::Eligible(display) => (Some(display), None),
            super::LocalFallback::Unavailable(why) => (None, why),
        };
        let failed_message = format!(
            "the remote run on {machine} failed at {}: {}{}",
            stage_name(*stage),
            crate::config::bounded(reason),
            if display.is_some() {
                "; running locally instead"
            } else {
                ""
            }
        );
        if display.is_some() {
            crate::summary::write_warning(&mut host.stderr, &failed_message);
        } else {
            crate::summary::write_error(&mut host.stderr, &failed_message);
        }
        if let Some(display) = display {
            return Ok(Ended::FallBack(display));
        }
        if let Some(why) = unavailable {
            crate::summary::write_warning(
                &mut host.stderr,
                &format!("local fallback unavailable: {why}"),
            );
        }
    }
    // An ending our own cancel caused is reported as what caused it. A command
    // that finished first keeps its own result.
    let unfinished = prestart.is_some() || matches!(result.outcome, RunOutcome::Cancelled);
    let started_in_time = observed
        .running
        .is_some_and(|running| windows.inherited.is_none_or(|deadline| running < deadline));
    let mut admission = false;
    let mut code = match observed.stop {
        Some(Stop::SessionEnded) if unfinished => {
            budget::finished(
                budget::Outcome::InternalError,
                None,
                observed.running,
                budget::Drain::Gapped,
                lease_state,
                1,
            );
            return Err(format!("{SESSION_ENDED}, so the remote run was cancelled"));
        }
        Some(Stop::Deadline) if unfinished && started_in_time => {
            result.outcome = RunOutcome::BudgetExpired;
            exit_code(&result.outcome)
        }
        Some(Stop::Deadline | Stop::Admission) if unfinished => {
            admission = true;
            budget::Origin::Admission.exit_code()
        }
        _ if signalled && prestart.is_some() => EXIT_CANCELLED,
        _ if not_ready => 1,
        // A prepare that failed carries its own exit status, but the command
        // never ran, so that status is not the command's to report.
        _ if prestart.is_some() => EXIT_INFRASTRUCTURE,
        _ => exit_code(&result.outcome),
    };

    let record_path = run
        .run_result
        .map(|path| {
            if let Some(artifacts) = run.artifacts {
                artifacts.check_record(path)?;
            }
            Ok::<_, String>(path)
        })
        .transpose();
    if code == 0 {
        if let Some(artifacts) = run.artifacts {
            if let Some(started) = observed.running {
                budget::arm_execution(started, budget::Phase::PrimaryCargo);
            }
            let returned = record_path.as_ref().map_err(Clone::clone).and_then(|path| {
                artifacts.retrieve(
                    &result,
                    *path,
                    |log, name, dest| transport.fetch_output(log, name, dest),
                    |workspace, files, result_path| {
                        if (host.interrupted)().is_some()
                            || (host.outer_ended)()
                            || passed(windows.inherited)
                        {
                            return Err("interrupted before publishing remote artifacts".to_owned());
                        }
                        crate::outputs::publish_returned(
                            workspace,
                            files,
                            result_path,
                            host.nested,
                            (host.output_store)()?,
                        )
                    },
                )
            });
            if let Err(reason) = returned {
                crate::summary::write_error(&mut host.stderr, &reason);
                code = (host.interrupted)().map_or(1, crate::process::signal_exit_code);
            }
        }
    }
    let written = record_path.and_then(|path| {
        path.map_or(Ok(()), |path| {
            record::write_remote(
                path,
                &result,
                requested.as_deref(),
                run.requested_platform,
                run.artifacts,
            )
        })
    });
    write_summary(
        host,
        run,
        &request.source.tree,
        &platform,
        &machine,
        slot,
        requested
            .as_deref()
            .unwrap_or("checkout or machine default"),
        &result,
    );
    report_budget(
        &result.outcome,
        admission,
        prestart.is_some(),
        code,
        &observed,
        lease_state,
    );
    match written {
        Ok(()) => {}
        Err(error) if code == 0 => return Err(error),
        Err(error) => {
            crate::summary::write_error(&mut host.stderr, &error);
        }
    }
    Ok(Ended::Exit(code))
}

/// Run the request, forwarding output as it arrives. A second thread cancels
/// at an inherited deadline, on a signal, when the outer session ends, or when
/// the admission window closes before the command starts.
fn watched(
    host: &mut Host<'_>,
    transport: &dyn Transport,
    lease: &MachineLease,
    request: &RunRequest,
    machine: &str,
) -> (Result<RunResult, String>, Observed) {
    let (interrupted, outer_ended, windows) = (host.interrupted, host.outer_ended, host.windows);
    let clock = host.clock;
    let reason = move |started: bool| {
        let now = clock();
        if windows.inherited.is_some_and(|deadline| now >= deadline) {
            Some(Stop::Deadline)
        } else if interrupted().is_some() {
            Some(Stop::Signal)
        } else if outer_ended() {
            Some(Stop::SessionEnded)
        } else if !started && windows.admission.is_some_and(|deadline| now >= deadline) {
            Some(Stop::Admission)
        } else {
            None
        }
    };
    let stop = OnceLock::new();
    let cancelled = AtomicBool::new(false);
    if let Some(reason) = reason(false) {
        let _ = stop.set(reason);
        cancelled.store(true, Ordering::SeqCst);
    }
    let child_started = AtomicBool::new(false);
    let mut running = None;
    let mut streamed = Sha256::new();
    let mut streamed_bytes = 0;
    let result = std::thread::scope(|scope| {
        let (done, wait) = mpsc::channel::<()>();
        let (cancelled_flag, started_flag, stop_cell) = (&cancelled, &child_started, &stop);
        scope.spawn(move || loop {
            if let Some(reason) = reason(started_flag.load(Ordering::SeqCst)) {
                let _ = stop_cell.set(reason);
                cancelled_flag.store(true, Ordering::SeqCst);
                return;
            }
            if wait.recv_timeout(WATCH) != Err(mpsc::RecvTimeoutError::Timeout) {
                return;
            }
        });
        // The prepare phase prints too, before the command has started, so
        // only output of the Running stage counts as the command's.
        let mut executing = false;
        let result = transport.run_remote_with_cancel(
            lease,
            request,
            &mut |event| match event {
                Event::Stage(RunStage::Waking) => {
                    let _ = writeln!(host.stderr, "oxide: waking {machine}");
                }
                Event::Stage(RunStage::Running) => {
                    executing = true;
                    running.get_or_insert_with(Instant::now);
                    child_started.store(true, Ordering::SeqCst);
                }
                Event::Stage(_) => executing = false,
                Event::Output(pipe, data) => {
                    if executing {
                        running.get_or_insert_with(Instant::now);
                        child_started.store(true, Ordering::SeqCst);
                    }
                    streamed.update(data);
                    streamed_bytes += data.len();
                    let sink = match pipe {
                        Pipe::Stdout => &mut host.stdout,
                        Pipe::Stderr => &mut host.stderr,
                    };
                    // A closed pipe loses output, never the command's result.
                    let _ = sink.write_all(data).and_then(|()| sink.flush());
                }
            },
            &cancelled,
        );
        drop(done);
        result
    });
    let observed = Observed {
        running,
        stop: stop.get().copied(),
        streamed,
        streamed_bytes,
    };
    (result, observed)
}

/// A result can be confirmed after its stream broke. When the retained log
/// holds more than arrived live, print it whole.
fn complete_output(
    host: &mut Host<'_>,
    transport: &dyn Transport,
    result: &RunResult,
    observed: &Observed,
    machine: &str,
) {
    if result.log.location.is_empty() || result.log.digest == digest(observed.streamed.clone()) {
        return;
    }
    // The two pipes can reach the log in another order, which changes the
    // digest without losing a byte; only a longer log is missing output.
    match transport.fetch_log(&result.log) {
        Ok(log) if log.len() > observed.streamed_bytes => {
            let _ = writeln!(
                host.stderr,
                "oxide: the live output from {machine} was incomplete; the full remote log follows"
            );
            let _ = host.stderr.write_all(&log);
        }
        Ok(_) => {}
        Err(error) => {
            let _ = writeln!(
                host.stderr,
                "oxide: could not check the live output against the remote log: {error}"
            );
        }
    }
}

fn digest(streamed: Sha256) -> String {
    format!("sha256:{}", oxide_storage::lower_hex(&streamed.finalize()))
}

/// The command's own code is never replaced, and never becomes success.
pub(super) fn exit_code(outcome: &RunOutcome) -> u8 {
    match outcome {
        RunOutcome::Exited { code } => u8::try_from(*code).unwrap_or(1),
        RunOutcome::Signalled { signal } => {
            128_u8.saturating_add(u8::try_from(*signal).unwrap_or(0))
        }
        RunOutcome::Cancelled => EXIT_CANCELLED,
        RunOutcome::BudgetExpired => budget::Origin::Execution.exit_code(),
        RunOutcome::Infrastructure { .. } => EXIT_INFRASTRUCTURE,
        RunOutcome::Unknown => EXIT_UNCONFIRMED,
    }
}

fn stage_name(stage: RunStage) -> &'static str {
    match stage {
        RunStage::Connecting => "Connecting",
        RunStage::Waking => "Waking",
        RunStage::Syncing => "Syncing",
        RunStage::Toolchain => "Toolchain",
        RunStage::Fetching => "Fetching",
        RunStage::Preparing => "Preparing",
        RunStage::Running => "Running",
        RunStage::Unknown => "Unknown",
    }
}

/// Where a run failed before its command started, with the reason. Barge
/// reports a failed prepare as that phase's own outcome, marked by
/// `failed_stage`, so an exit status there is not the command's.
fn prestart(result: &RunResult) -> Option<(RunStage, String)> {
    match (&result.outcome, result.failed_stage) {
        (RunOutcome::Infrastructure { stage, reason }, _) => Some((*stage, reason.clone())),
        (outcome, Some(RunStage::Preparing)) => Some((RunStage::Preparing, outcome_text(outcome))),
        _ => None,
    }
}

fn outcome_text(outcome: &RunOutcome) -> String {
    match outcome {
        RunOutcome::Exited { code } => format!("exited {code}"),
        RunOutcome::Signalled { signal } => format!("signalled {signal}"),
        RunOutcome::Cancelled => "cancelled".to_owned(),
        RunOutcome::BudgetExpired => "budget expired".to_owned(),
        RunOutcome::Infrastructure { stage, .. } => format!("failed at {}", stage_name(*stage)),
        RunOutcome::Unknown => "unknown outcome".to_owned(),
    }
}

fn short(tree: &str) -> &str {
    tree.get(..12).unwrap_or(tree)
}

#[allow(
    clippy::too_many_arguments,
    reason = "Remote summary gathers placement, run and result fields"
)]
fn write_summary(
    host: &mut Host<'_>,
    run: &Run<'_>,
    tree: &str,
    platform: &str,
    machine: &str,
    slot: u32,
    toolchain: &str,
    result: &RunResult,
) {
    let outcome_text_value = match (result.failed_stage, &result.outcome) {
        (Some(stage), _) => format!("failed at {}", stage_name(stage)),
        (None, outcome) => outcome_text(outcome),
    };
    let outcome_ok =
        result.failed_stage.is_none() && matches!(result.outcome, RunOutcome::Exited { code: 0 });
    let wake = result.waking_ms.map(Duration::from_millis);
    let log = match result.log.location.as_str() {
        "" => "none",
        location => location,
    };
    let cwd = result
        .cwd
        .as_deref()
        .unwrap_or(".")
        .escape_debug()
        .to_string();
    let environment = &host.environment;
    crate::summary::write_remote_with_env(
        &mut host.stderr,
        &crate::summary::RemoteSummary {
            profile: run.invocation.profile.label(),
            no_dep_debug: run.invocation.no_dep_debug,
            strategy: crate::runner::summary_strategy(run.invocation),
            platform,
            machine,
            slot,
            outcome: &outcome_text_value,
            outcome_ok,
            elapsed: run.started.elapsed(),
            wake,
            waited: run.waited,
            cwd: &cwd,
            tree: short(tree),
            toolchain,
            image: result.image.as_deref(),
            log,
        },
        |name| {
            environment
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.as_os_str())
        },
    );
}

/// The typed budget records, written once the outcome is known so that a local
/// fallback still arms its own clock.
fn report_budget(
    outcome: &RunOutcome,
    admission: bool,
    prestart: bool,
    code: u8,
    observed: &Observed,
    lease: budget::Lease,
) {
    if let Some(started) = observed.running {
        budget::arm_execution(started, budget::Phase::PrimaryCargo);
    }
    // A run that failed before its command started has no child status.
    let (kind, stop) = match outcome {
        _ if admission => (
            budget::Outcome::AdmissionDeadline,
            Some(budget::Origin::Admission),
        ),
        RunOutcome::BudgetExpired => (
            budget::Outcome::ExecutionDeadline,
            Some(budget::Origin::Execution),
        ),
        RunOutcome::Exited { .. } if !prestart => (budget::Outcome::ChildExit, None),
        RunOutcome::Signalled { .. } | RunOutcome::Cancelled if !prestart => {
            (budget::Outcome::ChildSignal, None)
        }
        RunOutcome::Unknown if !prestart => (budget::Outcome::UnconfirmedClosure, None),
        _ => (budget::Outcome::SpawnFailure, None),
    };
    if let Some(origin) = stop {
        budget::latch(origin);
        budget::report_stop(origin);
    }
    let status = match outcome {
        RunOutcome::Exited { code } if !prestart => Some(ExitStatus::from_raw((code & 0xff) << 8)),
        RunOutcome::Signalled { signal } if !prestart => Some(ExitStatus::from_raw(signal & 0x7f)),
        _ => None,
    };
    budget::finished(
        kind,
        status,
        observed.running,
        budget::Drain::Complete,
        lease,
        code,
    );
}
