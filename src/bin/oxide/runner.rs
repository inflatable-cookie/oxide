//! Leased Cargo/`exec` invocation lifecycle, slot custody and summary reporting.

use crate::cache_wait::CacheWait;
use crate::cli::{Invocation, Profile};
use crate::freshness::{Gate, Refusal};
use crate::identity::{RunPick, SlotKey};
use crate::run_snapshot::Snapshot;
use crate::session_broker::{BorrowStop, JoinedSession, PermitMode, SessionBroker, SUPPORTED};
use crate::store::{Acquired, Admission, Backend, Store};
use crate::watchdog::Watchdog;
use crate::{
    budget, capacity, cargo_lock, cargo_prune, child_temp, cli, cross, freshness, guidance,
    identity, incremental, outputs, platform, process, removable, store, summary, wrapper, CARGO,
    MIB,
};
use barge::run::{RunOutcome, RunStage};
use oxide_storage::lease::ReuseMeasurement;
use oxide_storage::timing::{self, Phase};
use std::ffi::OsString;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant, SystemTime};

pub(crate) fn apply_storage(
    command: &mut Command,
    build_dir: &Path,
    checkout: &Path,
    profile: Profile,
) {
    command
        .env("CARGO_BUILD_BUILD_DIR", build_dir)
        .env("CARGO_TARGET_DIR", checkout.join("target"))
        .env_remove("CARGO_BUILD_TARGET_DIR");
    apply_recipe(command, profile);
}

fn apply_recipe(command: &mut Command, profile: Profile) {
    for (name, value) in profile.dev_recipe() {
        match value {
            Some(value) => command.env(name, value),
            None => command.env_remove(name),
        };
    }
    wrapper::apply(command);
    crate::apple_launcher_env::sanitize_command(command);
}

fn apply_exec_zigbuild_cache(invocation: &Invocation, command: &mut Command) -> bool {
    match cross::exec_cache_salt(invocation) {
        Some(cross::ZigbuildCache::Salt(salt)) => {
            command.env("KACHE_KEY_SALT", salt);
            false
        }
        Some(cross::ZigbuildCache::Bypass) => {
            command.env("RUSTC_WRAPPER", "");
            summary::eprint_warning(
                "compiler cache: disabled (zigbuild target not explicit or ambiguous)",
            );
            true
        }
        None => false,
    }
}

/// Resolve the AGENTS.md-declared workspace when Cargo finds no manifest
/// from here (oxide#507). An explicit `--manifest-path` (already in
/// `invocation.manifest_path`) and any `Cargo.toml` Cargo itself would find
/// are never overridden. One covered workspace becomes the implicit
/// manifest: the field selects the lease identity, and commands Oxide
/// builds itself (modelled, building built-ins, `nextest`) also receive
/// `--manifest-path` so the Cargo child finds it too. `exec` and unknown
/// external tools keep their arguments exactly, as with an explicit exec
/// `--manifest-path`; they receive only the lease identity. Several covered
/// workspaces refuse, naming them and the flag to use.
fn resolve_implicit_workspace(invocation: &mut Invocation) -> Result<(), String> {
    if invocation.manifest_path.is_some() {
        return Ok(());
    }
    let Ok(cwd) = std::env::current_dir() else {
        return Ok(());
    };
    let Some(manifest) = guidance::resolve_implicit_manifest(&cwd)? else {
        return Ok(());
    };
    invocation.manifest_path = Some(manifest.clone());
    let injects = invocation.command != "exec"
        && (cli::models_profile_outputs(&invocation.command) || invocation.command == "nextest");
    if injects && !invocation.cargo_args.is_empty() {
        invocation.cargo_args.splice(
            1..1,
            [OsString::from("--manifest-path"), manifest.into_os_string()],
        );
    }
    Ok(())
}

pub(crate) fn run_invocation(mut invocation: Invocation) -> Result<u8, String> {
    LEASED.set(true);
    let front_door = timing::span(Phase::FrontDoor);
    resolve_implicit_workspace(&mut invocation)?;
    if let Some(cache) = barge_slot()? {
        drop(front_door);
        return run_barge_slot(invocation, &cache, None);
    }
    // A malformed platform request is refused before any effect.
    let platform = platform::select(&invocation, |name| std::env::var_os(name))?;
    let budgeted = invocation.budget.any();
    if budgeted {
        budget::install(invocation.budget)?;
    }
    process::install_signal_handlers()?;
    let joined = timing::timed(Phase::Session, JoinedSession::from_env)?;
    if let Some(deadline) = joined.as_ref().and_then(|session| session.deadline) {
        budget::cap_to_outer(deadline)?;
    }
    drop(front_door);
    let outcome = run_session(invocation, platform, joined.as_ref(), budgeted);
    if let Some(joined) = joined {
        // The slot is already released or retained according to writer
        // closure. EOF also clears membership if the acknowledgement is lost.
        let _ = timing::timed(Phase::Session, || joined.release());
    }
    outcome
}

pub(crate) fn in_barge_slot_env() -> bool {
    slot_vars(
        std::env::var_os("BARGE_WORK_DIR"),
        std::env::var_os("BARGE_CACHE_DIR"),
    )
    .is_some()
}

fn slot_vars(work: Option<OsString>, cache: Option<OsString>) -> Option<PathBuf> {
    work.filter(|value| !value.is_empty())?;
    cache.filter(|value| !value.is_empty()).map(PathBuf::from)
}

pub(crate) fn barge_slot() -> Result<Option<PathBuf>, String> {
    let cache = slot_vars(
        std::env::var_os("BARGE_WORK_DIR"),
        std::env::var_os("BARGE_CACHE_DIR"),
    );
    if cache.as_ref().is_some_and(|path| !path.is_dir()) {
        return Err("BARGE_CACHE_DIR must name an existing directory".to_owned());
    }
    Ok(cache)
}

pub(crate) fn run_barge_slot(
    mut invocation: Invocation,
    cache: &Path,
    final_target: Option<&Path>,
) -> Result<u8, String> {
    // Direct in-slot entry (platform build execution) resolves here too;
    // via `run_invocation` this is already done and is a no-op.
    resolve_implicit_workspace(&mut invocation)?;
    if let Some(platform) = invocation
        .platform
        .as_deref()
        .filter(|value| *value != "local")
    {
        return Err(format!(
            "refused --platform {platform}: already running inside a Barge slot"
        ));
    }
    if invocation.budget.any() {
        budget::install(invocation.budget)?;
    }
    process::install_signal_handlers()?;
    if budget::admission_expired() {
        return Ok(stop_for_admission(budget::Lease::Released));
    }
    if let Some(signal) = process::received_signal() {
        return Ok(process::signal_exit_code(signal));
    }
    let zigbuild = match cross::check(&invocation) {
        Ok(zigbuild) => zigbuild,
        Err(_) if budget::admission_expired() => {
            return Ok(stop_for_admission(budget::Lease::Released))
        }
        Err(reason) => return Err(reason),
    };
    let exec = invocation.command == "exec";
    let mut command = if exec {
        let (program, args) = invocation
            .tool
            .split_first()
            .ok_or("exec requires a command")?;
        let mut command = Command::new(program);
        command.args(args).stdin(exec_stdin());
        command
    } else {
        if invocation.command == "run" {
            invocation.cargo_args[0] = OsString::from("run");
            if !invocation.json_messages {
                if let Some(index) = invocation
                    .cargo_args
                    .iter()
                    .rposition(|arg| arg == "--message-format=json-render-diagnostics")
                {
                    invocation.cargo_args.remove(index);
                }
            }
            if !invocation.program_args.is_empty() {
                invocation.cargo_args.push(OsString::from("--"));
                invocation
                    .cargo_args
                    .extend(invocation.program_args.iter().cloned());
            }
        }
        cargo_build_command(&invocation)
    };
    command.env_remove("CARGO_BUILD_TARGET_DIR");
    if let Some(target) = final_target {
        // Keep fresh final files separate from the Barge-owned intermediate
        // cache. A zigbuild can never reuse a plain build or another floor's
        // intermediates, even when Barge puts them in the same slot.
        let build = zigbuild.as_ref().map_or_else(
            || "oxide-build".to_owned(),
            |recipe| format!("oxide-build-{}", identity::digest(&recipe.identity())),
        );
        command
            .env("CARGO_TARGET_DIR", target)
            .env("CARGO_BUILD_BUILD_DIR", cache.join(build));
    } else {
        command
            .env("CARGO_TARGET_DIR", cache.join("target"))
            .env_remove("CARGO_BUILD_BUILD_DIR");
    }
    if let Some(home) = barge_cargo_home() {
        command.env("CARGO_HOME", home);
    }
    apply_recipe(&mut command, invocation.profile);
    let kache_candidate = crate::config::compiler_cache_mode_from_env(
        std::env::var_os("OXIDE_COMPILER_CACHE").as_deref(),
    )
    .map(std::option::Option::unwrap_or_default)
    .and_then(wrapper::kache_barge_candidate);
    // oxide#494: only Oxide's own shim reports the incomplete-response
    // message, so only it gets a sentinel path.
    let kache_hint = match kache_candidate {
        Ok(kache) => match kache.prepare().and_then(|()| kache.ensure_daemon()) {
            Ok(start) => {
                if summary::is_verbose() {
                    summary::eprint_note(&format!(
                        "cache: {}",
                        summary::format_kache_detail(
                            &kache.program,
                            &kache.cache,
                            start.retried_after.as_deref(),
                        )
                    ));
                } else {
                    summary::eprint_note("cache: kache");
                }
                kache.apply(&mut command);
                let hint = kache_hint_path();
                command.env(wrapper::KACHE_HINT_ENV, &hint);
                Some(hint)
            }
            Err(reason) => {
                if budget::admission_expired() {
                    return Ok(stop_for_admission(budget::Lease::Released));
                }
                if let Some(signal) = process::received_signal() {
                    return Ok(process::signal_exit_code(signal));
                }
                wrapper::apply(&mut command);
                summary::eprint_warning(&format!("compiler cache: disabled ({reason})"));
                None
            }
        },
        Err(reason) => {
            wrapper::apply(&mut command);
            if reason == "disabled (config/env)" || reason == "not installed" {
                if summary::is_verbose() {
                    summary::eprint_note(&format!("compiler cache: {reason}"));
                }
            } else {
                summary::eprint_warning(&format!("compiler cache: {reason}"));
            }
            None
        }
    };
    if let Some(zigbuild) = &zigbuild {
        zigbuild.apply(&mut command, &cache.join("oxide-cross-cache"));
    }
    apply_exec_zigbuild_cache(&invocation, &mut command);
    if budget::admission_expired() {
        return Ok(stop_for_admission(budget::Lease::Released));
    }
    if let Some(signal) = process::received_signal() {
        return Ok(process::signal_exit_code(signal));
    }
    let mut group = match timing::timed(Phase::Spawn, || process::start_group(&mut command)) {
        Ok(group) => group,
        Err(error) if exec => {
            eprintln!(
                "oxide: could not start {}: {error}",
                wrapper::shown(&invocation.tool[0].to_string_lossy())
            );
            let code = if error.kind() == std::io::ErrorKind::NotFound {
                127
            } else {
                126
            };
            budget::finished(
                budget::Outcome::SpawnFailure,
                None,
                None,
                budget::Drain::NotReached,
                budget::Lease::Released,
                code,
            );
            return Ok(code);
        }
        Err(error) => {
            budget::finished(
                budget::Outcome::SpawnFailure,
                None,
                None,
                budget::Drain::NotReached,
                budget::Lease::Released,
                1,
            );
            return Err(format!("could not start Cargo: {error}"));
        }
    };
    let started = Instant::now();
    budget::arm_execution(
        started,
        if exec {
            budget::Phase::ExecTool
        } else {
            budget::Phase::PrimaryCargo
        },
    );
    let mut stop = process::Stop::new();
    let status = timing::timed(Phase::Child, || {
        process::wait_leader_budgeted(&mut group, &mut stop)
    })?;
    let closed = timing::timed(Phase::GroupClosure, || {
        process::wait_group_empty_budgeted(group.id, &mut stop)
    })
    .is_some();
    if let Some(origin) = budget::origin() {
        budget::report_stop(origin);
    }
    let code = status.map_or(1, process::exit_code);
    let code = if closed || final_target.is_none() {
        code
    } else {
        1
    };
    let code = process::received_signal().map_or(code, process::signal_exit_code);
    let code = budget::exit_code(code);
    // oxide#494: an in-slot command prints no post-build summary, so the
    // incomplete-response hint follows the child's own output directly.
    if take_kache_hint_hit(kache_hint.as_deref()) && code != 0 {
        summary::eprint_warning(wrapper::KACHE_INCOMPLETE_HINT);
    }
    let outcome = if !closed {
        budget::Outcome::UnconfirmedClosure
    } else if budget::origin() == Some(budget::Origin::Execution) {
        budget::Outcome::ExecutionDeadline
    } else if status
        .is_some_and(|status| std::os::unix::process::ExitStatusExt::signal(&status).is_some())
    {
        budget::Outcome::ChildSignal
    } else {
        budget::Outcome::ChildExit
    };
    budget::finished(
        outcome,
        status,
        Some(started),
        budget::Drain::NotReached,
        if closed {
            budget::Lease::Released
        } else {
            budget::Lease::Held
        },
        code,
    );
    Ok(code)
}

pub(crate) fn barge_cargo_home() -> Option<PathBuf> {
    std::env::var_os("BARGE_SHARED_CACHE_DIR")
        .filter(|value| !value.is_empty())
        .map(|shared| PathBuf::from(shared).join("cargo"))
}

fn run_session(
    invocation: Invocation,
    platform: Option<platform::Selection>,
    joined: Option<&JoinedSession>,
    budgeted: bool,
) -> Result<u8, String> {
    if budget::admission_expired() {
        return Ok(stop_for_admission(budget::Lease::Released));
    }
    if let Some(signal) = process::received_signal() {
        return Ok(process::signal_exit_code(signal));
    }
    if let Some(joined) = joined {
        joined.check_live()?;
    }
    // An exec hand-off would discard the membership and restart its clock.
    if let Some(code) = timing::timed(Phase::Handoff, || {
        crate::handoff::preflight(budgeted || joined.is_some())
    }) {
        return Ok(code);
    }
    let (record, reserved, mut display, requested_platform) = match platform {
        Some(selection) => match timing::timed(Phase::Placement, || {
            platform::run(&invocation, selection, joined)
        })? {
            platform::Dispatch::Exit(code) => return Ok(code),
            platform::Dispatch::Local(local) => (
                local.record,
                local.reserved,
                local.display,
                local.requested_platform,
            ),
        },
        None => (None, None, None, None),
    };
    oxide_storage::lease::admission_cost::start_summary();
    let outcome = run_invocation_inner(
        invocation,
        joined,
        record,
        reserved,
        requested_platform.as_deref(),
    );
    if let Some(display) = display.as_deref_mut() {
        display.give_back();
    }
    if let Some(summary) = oxide_storage::lease::admission_cost::take_summary() {
        if summary::is_verbose() {
            summary::eprint_note(&summary);
        }
    }
    outcome
}

thread_local! {
    static LEASED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Print this leased command's one opt-in timing line (`OXIDE_TIMING=1`), once.
/// Any other command prints none.
pub(crate) fn print_timing() {
    if let Some(line) = timing::take_line().filter(|_| LEASED.get()) {
        eprintln!("{line}");
    }
}

/// Result of a single runner stage: either continue with state or exit early.
enum Step<T> {
    Continue(T),
    Exit(u8),
}

enum KacheOutcome {
    Off(String),
    NotInstalled,
    InheritedOptIn,
    Disabled(String),
}

struct PreparedInvocation {
    store: Store,
    kache: Option<wrapper::Kache>,
    kache_outcome: Option<KacheOutcome>,
    key: SlotKey,
    planned: Option<outputs::Plan>,
    pool_fallback: Option<String>,
    derives_from_receipt: bool,
    _output_use: Option<std::fs::File>,
    _output_expiry: crate::prune::ExpiryHandoff,
    selection_mode: Option<removable::DriveMode>,
    fallback_reason: Option<String>,
    zigbuild: Option<cross::Zigbuild>,
    exec: bool,
    run: bool,
}

struct LeaseRequest<'a> {
    store: &'a Store,
    key: &'a SlotKey,
    profile: Profile,
    resolution: &'a cli::Resolution,
    label: Option<&'a str>,
    joined: Option<&'a JoinedSession>,
}

struct OutputBindPlan<'a> {
    planned: Option<&'a outputs::Plan>,
    pool_fallback: Option<&'a str>,
    derives_from_receipt: bool,
}

struct BoundSession {
    held: store::Lease,
    gate: Gate,
    binding: outputs::OutputBinding,
}

struct PreparedPrimary {
    cargo: Command,
    chosen_temp: child_temp::Chosen,
    zigbuild_cache_bypassed: bool,
    inherited_wrapper: wrapper::Inherited,
    wrapper_policy: wrapper::Policy,
    test_temp: Option<crate::test_temp::Outcome>,
    prune_session: Option<cargo_prune::Session>,
    kache_build: Option<SystemTime>,
    /// Per-command sentinel the Kache shim creates when its compiler output
    /// carries the daemon's incomplete-response message (oxide#494). Set as
    /// `OXIDE_KACHE_HINT_FILE` on the child only when Oxide's own Kache shim
    /// wraps this command's compilers. Checked after the group closes.
    kache_hint: Option<PathBuf>,
    /// Whether Oxide's managed Kache wrapper was actually activated after
    /// ensuring the shared daemon started with its runtime-owned temp dir.
    kache_active: bool,
    /// First failed start summary when `ensure_daemon()` succeeded on retry.
    kache_retried_after: Option<String>,
    /// Disable reason when `kache.ensure_daemon()` fails after lease setup.
    kache_disabled: Option<String>,
}

struct PrimaryExecution<'session> {
    outcome: Result<(Option<ExitStatus>, Option<RunTarget>, bool), String>,
    execution_started: Option<Instant>,
    closed_build: Option<cargo_prune::ClosedBuild>,
    budget_stop: process::Stop<'session>,
    watchdog: Option<Watchdog>,
    target_entries_before: Option<Vec<String>>,
    /// Whether the shim saw Kache's incomplete-response message during this
    /// command's compilers (oxide#494). The sentinel file is already removed.
    kache_hint_hit: bool,
}

impl PrimaryExecution<'_> {
    fn cargo_succeeded(&self) -> bool {
        self.outcome
            .as_ref()
            .is_ok_and(|(status, _, _)| status.is_some_and(|status| status.success()))
            && !self.watchdog.as_ref().is_some_and(Watchdog::stopped)
            && budget::origin().is_none()
            && process::received_signal().is_none()
    }
}

#[derive(Clone, Copy)]
struct OwnedProgram<'a> {
    program: &'a Path,
    manifest: &'a Path,
    args: &'a [OsString],
}

struct ProgramCustody<'a> {
    store: &'a Store,
    held: store::Lease,
    origin: Option<freshness::Built>,
    execution_started: Option<Instant>,
    child_temp: &'a child_temp::Chosen,
    prune_session: Option<cargo_prune::Session>,
    kache_build: Option<SystemTime>,
    closed_build: Option<cargo_prune::ClosedBuild>,
}

impl ProgramCustody<'_> {
    /// Prune stale Cargo units and Kache graphs under the exclusive hold, then release it.
    fn finish_and_release(
        self,
        prune_successful: bool,
        status: Option<ExitStatus>,
    ) -> Result<store::ReleaseDisposition, String> {
        oxide_storage::release_trace::phase("stale unit pruning", || {
            let _timing = timing::span(Phase::Prune);
            let _ = cargo_prune::finish(
                &self.held,
                self.store.control(),
                self.prune_session,
                prune_successful,
                self.kache_build,
                self.closed_build,
            );
            // Records of slots the pool's own capacity eviction removed.
            let _ =
                crate::unit_records::sweep_removed_slots(&self.store.pool, self.store.control());
        });
        if status.is_some() {
            self.store.release_finished(self.held, self.origin)
        } else {
            self.store.release(self.held, self.origin)
        }
    }
}

struct SummaryContext<'a> {
    store: &'a Store,
    invocation: &'a Invocation,
    slot: &'a str,
    warm: bool,
    measured: Option<&'a ReuseMeasurement>,
    started: Instant,
    waits: &'a store::WaitAccounting,
    cache: OwnedCacheSummary,
    /// Whether Oxide's own Kache shim wrapped this command's compilers.
    /// Together with the shim's sentinel this decides the incomplete-response
    /// hint (oxide#494): the hint fires only for Oxide-managed Kache, never
    /// for an inherited wrapper or a bypassed cache.
    kache_active: bool,
    outputs: OwnedOutputsSummary,
    freshness_note: Option<String>,
    zigbuild_glibc: Option<&'a str>,
    requested_platform: Option<&'a str>,
    temp_note: String,
    temp_warning: Option<String>,
    permanent_fallback: Option<&'a str>,
}

enum OwnedCacheSummary {
    Kache {
        program: PathBuf,
        store: PathBuf,
        retried_after: Option<String>,
    },
    Off {
        reason: String,
        wrapper_note: Option<String>,
    },
    NotInstalled {
        wrapper_note: Option<String>,
    },
    Unqualified {
        name: Option<String>,
        warning: String,
    },
    Disabled {
        reason: String,
        wrapper_note: Option<String>,
    },
}

impl OwnedCacheSummary {
    fn as_summary(&self) -> summary::CacheSummary<'_> {
        match self {
            Self::Kache {
                program,
                store,
                retried_after,
            } => summary::CacheSummary::Kache {
                program,
                store,
                retried_after: retried_after.as_deref(),
            },
            Self::Off {
                reason,
                wrapper_note,
            } => summary::CacheSummary::Off {
                reason,
                wrapper_note: wrapper_note.as_deref(),
            },
            Self::NotInstalled { wrapper_note } => summary::CacheSummary::NotInstalled {
                wrapper_note: wrapper_note.as_deref(),
            },
            Self::Unqualified { name, warning } => summary::CacheSummary::Unqualified {
                name: name.clone(),
                warning: warning.clone(),
            },
            Self::Disabled {
                reason,
                wrapper_note,
            } => summary::CacheSummary::Disabled {
                reason,
                wrapper_note: wrapper_note.as_deref(),
            },
        }
    }
}

enum OwnedOutputsSummary {
    TargetDir {
        verbose_note: Option<String>,
    },
    LeasedSlot,
    External {
        root: PathBuf,
        tag: Option<String>,
        verbose_note: String,
    },
}

impl OwnedOutputsSummary {
    fn as_summary(&self) -> summary::OutputsSummary<'_> {
        match self {
            Self::TargetDir { verbose_note } => summary::OutputsSummary::TargetDir {
                verbose_note: verbose_note.as_deref(),
            },
            Self::LeasedSlot => summary::OutputsSummary::LeasedSlot,
            Self::External {
                root,
                tag,
                verbose_note,
            } => summary::OutputsSummary::External {
                root,
                tag: tag.as_deref(),
                verbose_note,
            },
        }
    }
}

fn run_invocation_inner(
    mut invocation: Invocation,
    joined: Option<&JoinedSession>,
    record: Option<Box<platform::LocalRecord>>,
    reserved: Option<Box<platform::ReservedLocal>>,
    requested_platform: Option<&str>,
) -> Result<u8, String> {
    let (selected, permit) = match reserved {
        Some(reserved) => (Some(reserved.pool), Some(reserved.permit)),
        None => (None, None),
    };
    let prepared = match prepare_invocation(&mut invocation, selected)? {
        Step::Continue(prepared) => prepared,
        Step::Exit(code) => return Ok(code),
    };
    let started = Instant::now();
    let mut waits = store::WaitAccounting::default();
    let mut grants = LeaseGrants::new();
    grants.reserved = permit;
    let resolution = cli::resolution(&invocation.cargo_args);
    let label = exec_label(&invocation.tool);
    // The settle worker starts before the admission so trash an earlier
    // command could not finish is deleted outside the locks this command is
    // about to take, and a later kick picks up this admission's own evictions
    // (oxide#324). It never deletes under the pool lock.
    let mut trash = TrashSettler::start(prepared.store.pool.clone(), joined);
    let request = LeaseRequest {
        store: &prepared.store,
        key: &prepared.key,
        profile: invocation.profile,
        resolution: &resolution,
        label: label.as_deref(),
        joined,
    };
    let bind_plan = OutputBindPlan {
        planned: prepared.planned.as_ref(),
        pool_fallback: prepared.pool_fallback.as_deref(),
        derives_from_receipt: prepared.derives_from_receipt,
    };
    let session = match acquire_and_bind(&request, &bind_plan, &mut waits, &mut grants)? {
        Step::Continue(session) => session,
        Step::Exit(code) => return Ok(code),
    };
    // Admission may have evicted idle slots. Now that the pool and admission
    // locks are released, Barge can delete their trash alongside this command's
    // writer (oxide#324).
    trash.kick();
    for warning in &session.binding.outcome.warnings {
        summary::eprint_warning(&format!("WARNING: {warning}"));
    }
    let output_note = session.binding.outcome.note.clone();
    let output_tag = session.binding.outcome.summary_tag.clone();
    let output_root = session.binding.outcome.root.clone();
    let (held, mut primary) =
        match prepare_primary_command(&prepared, &invocation, session.held, &waits)? {
            Step::Continue(ready) => ready,
            Step::Exit(code) => return Ok(code),
        };
    let (mut held, mut execution) = match execute_primary_group(
        &prepared,
        &invocation,
        held,
        session.binding,
        &mut primary,
        joined,
    )? {
        Step::Continue(executed) => executed,
        Step::Exit(code) => return Ok(code),
    };
    let _timing = timing::span(Phase::Closeout);
    if execution.cargo_succeeded() {
        held.completed_graph.clone_from(&prepared.key.graph);
    }
    let slot = held.slot_id.clone();
    let warm = held.reused;
    let measured = held.measured.clone();
    // The one bounded notice for what this tool created in the checkout's real
    // target (oxide#164). Printed after the writer's group closed and before
    // the summary, once, and only on the receipt-derived profile-member layout.
    if let Some(note) = oxide_storage::release_trace::phase("tool directory notice", || {
        outputs::tool_directories_note(
            &prepared.key.checkout,
            execution.target_entries_before.as_deref(),
        )
    }) {
        summary::eprint_note(&note);
    }
    let cache = build_cache_summary(&prepared, &primary);
    let outputs = if invocation.uses_slot_test_target() {
        OwnedOutputsSummary::LeasedSlot
    } else if let Some(root) = output_root.clone() {
        OwnedOutputsSummary::External {
            root,
            tag: output_tag,
            verbose_note: output_note.unwrap_or_else(|| "owned outputs".to_owned()),
        }
    } else {
        OwnedOutputsSummary::TargetDir {
            verbose_note: output_note,
        }
    };
    let temp_note = match &primary.test_temp {
        Some(test_temp) => format!("{}, {}", primary.chosen_temp.note(), test_temp.note),
        None => primary.chosen_temp.note(),
    };
    let temp_warning = primary
        .test_temp
        .as_ref()
        .and_then(|test_temp| test_temp.warning.clone());
    let permanent_fallback = (prepared.selection_mode == Some(removable::DriveMode::Permanent))
        .then_some(prepared.fallback_reason.as_deref())
        .flatten();
    let freshness_note = session.gate.describe();
    let origin = oxide_storage::release_trace::phase("freshness finish", || {
        timing::timed(Phase::Freshness, || {
            session.gate.finish(&prepared.key.checkout)
        })
    });
    let summary = SummaryContext {
        store: &prepared.store,
        invocation: &invocation,
        slot: &slot,
        warm,
        measured: measured.as_ref(),
        started,
        waits: &waits,
        cache,
        kache_active: primary.kache_active,
        outputs,
        freshness_note,
        zigbuild_glibc: prepared.zigbuild.as_ref().map(cross::Zigbuild::glibc),
        requested_platform,
        temp_note,
        temp_warning,
        permanent_fallback,
    };
    let mut custody = ProgramCustody {
        store: &prepared.store,
        held,
        origin,
        execution_started: execution.execution_started,
        child_temp: &primary.chosen_temp,
        prune_session: primary.prune_session,
        kache_build: primary.kache_build,
        closed_build: execution.closed_build,
    };
    let mut snapshot = None;
    if let Some(target) = successful_run_target(&execution) {
        let joined = execution.budget_stop.is_joined();
        let bounded = budget::has_execution();
        let converted = output_root.is_some();
        let owned_temp = matches!(&primary.chosen_temp, child_temp::Chosen::Oxide(_));
        let keep_lease = converted || bounded || joined;
        let program = output_root
            .as_deref()
            .and_then(|root| {
                oxide_storage::release_trace::phase("program target resolution", || {
                    outputs::program_target(&prepared.key.checkout, root, &target.program)
                })
            })
            .unwrap_or_else(|| target.program.clone());
        // Keep the existing custody for all budget options, including an
        // admission-only budget or budget events.
        if converted && !invocation.budget.any() && !bounded && !joined {
            // Capture the image while the checkout's lease still fences clean
            // and relink. The saved image and any run temp outlive slot reuse.
            match Snapshot::prepare(program.clone(), owned_temp) {
                Ok(prepared) => snapshot = Some(prepared),
                Err(error) => summary::eprint_warning(&format!(
                    "warning: {error}; falling back to the original executable under the held slot lease"
                )),
            }
        }
        if snapshot.is_none() && (keep_lease || owned_temp) && process::received_signal().is_none()
        {
            // Unconverted runs with slot-owned temp also keep their lease
            // until the last writer to that directory has exited.
            custody.held.finish_artifact_publication();
            let manifest = target.manifest.clone();
            print_summary(&summary, None);
            if keep_lease {
                if let Some(origin) = budget::origin() {
                    budget::report_stop(origin);
                }
            }
            return run_owned_program(
                custody,
                OwnedProgram {
                    program: &program,
                    manifest: &manifest,
                    args: &invocation.program_args,
                },
                &mut execution.budget_stop,
                &mut trash,
            );
        }
    }
    finish_released_invocation(custody, &summary, execution, record, snapshot, &mut trash)
}

struct PendingRustc(Option<std::thread::JoinHandle<Result<String, String>>>);

impl Drop for PendingRustc {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            let _ = handle.join();
        }
    }
}

fn prepare_invocation(
    invocation: &mut Invocation,
    selected: Option<removable::Selected>,
) -> Result<Step<PreparedInvocation>, String> {
    let exec = invocation.command == "exec";
    let run = invocation.command == "run";
    // A preparation step stopped by the admission window is the admission
    // deadline (124), never an internal error: the window is what refused it.
    macro_rules! prep {
        ($value:expr) => {
            match $value {
                Ok(value) => value,
                Err(error) => {
                    if budget::admission_expired() {
                        return Ok(Step::Exit(stop_for_admission(budget::Lease::Released)));
                    }
                    return Err(error);
                }
            }
        };
    }
    if let Some(code) = prep!(timing::timed(Phase::Workspace, || {
        pick_run_target(invocation)
    })) {
        return Ok(Step::Exit(code));
    }
    if budget::admission_expired() {
        return Ok(Step::Exit(stop_for_admission(budget::Lease::Released)));
    }
    // A cross build that cannot succeed refuses before any pool effect.
    let zigbuild = prep!(timing::timed(Phase::Workspace, || cross::check(invocation)));
    if budget::admission_expired() {
        return Ok(Step::Exit(stop_for_admission(budget::Lease::Released)));
    }
    // `rustc -vV` runs in the inherited working directory and environment,
    // independent of the workspace, pool and outputs steps below. Run it on a
    // worker thread so its spawn latency overlaps those reads.
    let rustc_deadline = budget::admission_deadline();
    let mut pending_rustc = PendingRustc(Some(std::thread::spawn(move || {
        identity::rustc_version_until(None, rustc_deadline)
    })));
    let internal = if selected.is_none() {
        Some(prep!(timing::timed(
            Phase::StoreOpen,
            Store::open_or_create
        )))
    } else {
        None
    };
    if budget::admission_expired() {
        return Ok(Step::Exit(stop_for_admission(budget::Lease::Released)));
    }
    let checkout = prep!(timing::timed(Phase::Workspace, || {
        identity::locate_workspace(CARGO, invocation.manifest_path.as_deref())
    }));
    if budget::admission_expired() {
        return Ok(Step::Exit(stop_for_admission(budget::Lease::Released)));
    }
    // The final-output destination is part of the slot's compatibility
    // identity: a slot's uplifted artifacts belong to one real root. The
    // destination is the one the binding below will select, so the key and the
    // bound root cannot disagree. An ephemeral or detached checkout adds
    // nothing, so its keys are unchanged.
    // The intermediate pool is selected first: outputs select the external
    // root only when this command's slot comes from the removable pool, whose
    // watchdog supervises the drive's removal.
    let selected = match (selected, internal) {
        (Some(selected), _) => selected,
        (None, Some(internal)) => prep!(timing::timed(Phase::StoreOpen, || {
            removable::select(internal)
        })),
        (None, None) => unreachable!("a build has a selected or internal pool"),
    };
    let output_control = selected.store.owner_control().to_path_buf();
    let output_expiry = crate::prune::ExpiryHandoff(output_control.clone());
    if budget::admission_expired() {
        return Ok(Step::Exit(stop_for_admission(budget::Lease::Released)));
    }
    let selection_mode = selected.mode;
    let fallback_reason = selected.fallback_reason.clone();
    let pool_fallback = (!selected.removable && selection_mode.is_some()).then(|| {
        fallback_reason
            .clone()
            .unwrap_or_else(|| "the removable pool is not selected".to_owned())
    });
    // A fresh checkout on the selected permanent drive converts its target
    // before the destination is planned and keyed (oxide#121). Its barrier is
    // released before this command takes a slot.
    let outputs_span = timing::span(Phase::Outputs);
    prep!(outputs::auto_adopt(&selected.store, &checkout, &selected));
    if budget::admission_expired() {
        return Ok(Step::Exit(stop_for_admission(budget::Lease::Released)));
    }
    drop(outputs_span);
    let store = selected.store;
    let output_use = prep!(outputs::prepare_for_expiry(
        &store,
        &checkout,
        pool_fallback.as_deref()
    ));
    let cache_pool = if store.backend == Backend::ApfsVolume {
        &store.payload
    } else {
        &store.pool
    };
    let cache_settings = store::settings()?;
    let (kache, kache_outcome) = match wrapper::kache_candidate(
        cache_settings.compiler_cache,
        cache_settings.compiler_cache_max_size,
        cache_pool,
    ) {
        Ok(candidate) => match candidate.prepare() {
            Ok(()) => (Some(candidate), None),
            Err(reason) => (
                None,
                Some(KacheOutcome::Disabled(format!("disabled ({reason})"))),
            ),
        },
        Err(reason) if reason == "disabled (config/env)" => (None, Some(KacheOutcome::Off(reason))),
        Err(reason) if reason == "not installed" => (None, Some(KacheOutcome::NotInstalled)),
        Err(reason) if reason == "inherited wrapper explicitly enabled" => {
            (None, Some(KacheOutcome::InheritedOptIn))
        }
        Err(reason) => (None, Some(KacheOutcome::Disabled(reason))),
    };
    // The declaration is pure parsing and is computed BEFORE the reservation:
    // the pre-lease reservation needs the same requested member set binding
    // will use, and a command this checkout refuses on layout or an unmodelled
    // command name now refuses before any authority write (oxide#133).
    //
    // oxide#164: an external subcommand is Cargo running `cargo-<name>`, which
    // is exactly what `oxide exec -- cargo <name>` runs, so it derives its
    // member set from this checkout's committed receipt through the SAME
    // function as a derived `exec`. One path, one key, one set of refusals.
    let outputs_span = timing::span(Phase::Outputs);
    let derives_from_receipt =
        cli::derives_from_receipt(&invocation.command, &invocation.declared_outputs);
    let declaration = prep!(outputs::lease_declaration(
        invocation,
        Some(&output_control),
        &checkout,
        pool_fallback.as_deref(),
    ));
    // A future owned root gets its durable random nonce reserved before the
    // destination is planned and keyed (oxide#129); the binding lock is
    // released again before this command waits for a slot. A derived profile
    // plan is a subset of the receipt's own placements, so it reserves
    // nothing: the root it binds already exists and no member is new. A derived
    // set that is EMPTY names no placement, and a whole-target plan there can
    // name a FUTURE root (the first local fallback), so it keeps the shipped
    // reservation path (oxide#164 review finding).
    if outputs::needs_reservation(derives_from_receipt, &declaration) {
        prep!(outputs::reserve(
            &store,
            Some(&output_control),
            &checkout,
            &declaration,
            pool_fallback.as_deref(),
        ));
    }
    if budget::admission_expired() {
        return Ok(Step::Exit(stop_for_admission(budget::Lease::Released)));
    }
    // #133 supplies the profile declaration; #140 keeps the admission window
    // around the same preparation step.
    let planned = prep!(outputs::planned_destination(
        Some(&output_control),
        &checkout,
        &declaration,
        pool_fallback.as_deref(),
    ));
    let mut destination = outputs::destination_facts(planned.as_ref());
    if invocation.shares_test_slot() {
        // Leased tests share a slot with the commands that never compile a
        // checkout-target test unit, so the warm dependency units carry over.
        // Older test units that read CARGO_BIN_EXE at compile time remain
        // path-sensitive; repository tests now resolve those binaries at run
        // time, removing that direct input. Other Kache inputs still determine
        // whether a unit matches across slots.
        destination.insert_str(0, cli::SHARED_TEST_SLOT_FACTS);
    }
    drop(outputs_span);
    let _timing = timing::span(Phase::Workspace);
    let incremental_key = incremental::key_component(&checkout, invocation);
    // A zigbuild slot is never shared with a plain build of the same triple,
    // or with another floor or tool version.
    let recipe = match &zigbuild {
        Some(zigbuild) => format!("{}:{}", invocation.recipe_key(), zigbuild.identity()),
        None => invocation.recipe_key().to_owned(),
    };
    let rustc = prep!(pending_rustc
        .0
        .take()
        .expect("rustc thread spawned")
        .join()
        .map_err(|_| "rustc version query panicked".to_owned())
        .and_then(|result| result));
    let mut key = prep!(SlotKey::resolve_in_with_rustc(
        &checkout,
        &recipe,
        invocation.target.as_deref(),
        &destination,
        &incremental_key,
        &rustc,
    ));
    key.graph = crate::graph::Graph::resolve(invocation, &checkout, &recipe);
    key.checkout_artifacts = cargo_lock::CheckoutArtifacts::resolve(invocation, key.graph.as_ref());
    if budget::admission_expired() {
        return Ok(Step::Exit(stop_for_admission(budget::Lease::Released)));
    }
    if !selected.removable {
        if selection_mode == Some(removable::DriveMode::Permanent) {
            if let Some(reason) = fallback_reason.as_deref() {
                summary::eprint_warning(&format!(
                    "WARNING: permanent removable mode fell back to the internal pool ({reason})"
                ));
            }
        } else if let Some(note) = &selected.note {
            summary::eprint_warning(note);
        }
    }
    Ok(Step::Continue(PreparedInvocation {
        store,
        kache,
        kache_outcome,
        key,
        planned,
        pool_fallback,
        derives_from_receipt,
        _output_use: output_use,
        _output_expiry: output_expiry,
        selection_mode,
        fallback_reason,
        zigbuild,
        exec,
        run,
    }))
}

fn acquire_and_bind(
    request: &LeaseRequest<'_>,
    bind_plan: &OutputBindPlan<'_>,
    waits: &mut store::WaitAccounting,
    grants: &mut LeaseGrants,
) -> Result<Step<BoundSession>, String> {
    let (held, gate) = match lease_with_gate(request, waits, grants)? {
        Ok(leased) => leased,
        Err(Stop::Signal(signal)) => return Ok(Step::Exit(process::signal_exit_code(signal))),
        Err(Stop::Cargo(code)) => return Ok(Step::Exit(code)),
        Err(Stop::Admission) => return Ok(Step::Exit(stop_for_admission(budget::Lease::Released))),
    };
    if budget::admission_expired() {
        let origin = held.prior.unchanged();
        return match stop_after_release(request.store.release(held, origin)) {
            Ok(code) => Ok(Step::Exit(code)),
            Err(reason) => Err(reason),
        };
    }
    if let Some(signal) = process::received_signal() {
        let origin = held.prior.unchanged();
        request.store.release(held, origin)?;
        return Ok(Step::Exit(process::signal_exit_code(signal)));
    }
    // Bind the checkout's owned output root once, before Cargo starts. The
    // lease just taken is this checkout's exclusive barrier: `oxide clean`
    // and another command wait for it, so the swap cannot redirect a running
    // command.
    // The transition runs under this checkout's output barrier, which waits
    // for every other cooperative command in the checkout to close and blocks
    // new ones until the link is published. It binds exactly the destination
    // the slot was keyed for, or refuses.
    let _outputs_span = timing::span(Phase::Outputs);
    let binding = match outputs::bind_for_command(
        request.store,
        &request.key.checkout,
        held.record_id(),
        bind_plan.planned,
        bind_plan.pool_fallback,
        // A derived command — `oxide exec` without `--output`, or any external
        // subcommand — may create the absent member directory of its own
        // verified, committed root (oxide#162, oxide#164); every other command
        // keeps the existing refusal (`derives_from_receipt` is false for
        // them).
        bind_plan.derives_from_receipt,
    ) {
        Ok(binding) => binding,
        Err(reason) => {
            let origin = held.prior.unchanged();
            let release = request.store.release(held, origin);
            if budget::admission_expired() {
                return match stop_after_release(release) {
                    Ok(code) => Ok(Step::Exit(code)),
                    Err(released) => Err(released),
                };
            }
            match release {
                Ok(_) => return Err(reason),
                Err(released) => return Err(release_failed(released)),
            }
        }
    };
    if budget::admission_expired() {
        let origin = held.prior.unchanged();
        return match stop_after_release(request.store.release(held, origin)) {
            Ok(code) => Ok(Step::Exit(code)),
            Err(reason) => Err(reason),
        };
    }
    Ok(Step::Continue(BoundSession {
        held,
        gate,
        binding,
    }))
}

pub(crate) fn cargo_build_command(invocation: &Invocation) -> Command {
    let mut cargo = Command::new(CARGO);
    let args = &invocation.cargo_args;
    let separator = args
        .iter()
        .position(|arg| arg == "--")
        .unwrap_or(args.len());
    let (options, trailing) = args.split_at(separator);
    match &invocation.glibc {
        Some(glibc) => cargo.args(cross::zigbuild_options(options, glibc)),
        None => cargo.args(options),
    };
    // Keep this recipe override out of caller config analysis and put it after
    // the subcommand so external Cargo tools such as Clippy receive it too.
    if invocation.no_dep_debug {
        cargo.args(["--config", cli::NO_DEP_DEBUG_CONFIG]);
    }
    cargo.args(trailing);
    cargo
}

fn prepare_primary_command(
    prepared: &PreparedInvocation,
    invocation: &Invocation,
    mut held: store::Lease,
    waits: &store::WaitAccounting,
) -> Result<Step<(store::Lease, PreparedPrimary)>, String> {
    let _timing = timing::span(Phase::ChildSetup);
    let config_args = if cli::reads_config_args(&invocation.command) {
        &invocation.cargo_args[..]
    } else {
        &[]
    };
    let wrapper_policy = wrapper::Policy::from_env();
    let mut cargo = match invocation.tool.split_first() {
        Some((program, args)) => {
            let mut tool = Command::new(program);
            tool.args(args).stdin(exec_stdin());
            tool
        }
        None => cargo_build_command(invocation),
    };
    apply_storage(
        &mut cargo,
        &held.build_dir,
        &prepared.key.checkout,
        invocation.profile,
    );
    if invocation.uses_slot_test_target() {
        // Cargo unlinks an existing final binary before uplifting its
        // replacement. A test may still be spawning its binary while a peer
        // publishes in the checkout, so keep the test's copy under its lease.
        cargo.env(
            "CARGO_TARGET_DIR",
            held.build_dir.with_file_name("test-target"),
        );
    }
    let (kache_active, kache_retried_after, kache_disabled) = match &prepared.kache {
        Some(kache) => match kache.ensure_daemon() {
            Ok(start) => {
                kache.apply(&mut cargo);
                (true, start.retried_after, None)
            }
            Err(reason) => {
                wrapper::apply(&mut cargo);
                (false, None, Some(format!("disabled ({reason})")))
            }
        },
        None => (false, None, None),
    };
    let inherited_wrapper = if kache_active {
        wrapper::Inherited::None
    } else {
        wrapper::inherited(config_args)
    };
    // oxide#494: only Oxide's own shim reports the incomplete-response
    // message, so only it gets a sentinel path. An inherited wrapper keeps
    // its environment untouched.
    let kache_hint = kache_active.then(|| {
        let hint = kache_hint_path();
        cargo.env(wrapper::KACHE_HINT_ENV, &hint);
        hint
    });
    if let Some(zigbuild) = &prepared.zigbuild {
        let cache = held
            .build_dir
            .parent()
            .ok_or_else(|| "the held slot path has no directory".to_owned())
            .and_then(|base| zigbuild.prepare_cache(base));
        match cache {
            Ok(cache) => zigbuild.apply(&mut cargo, &cache),
            Err(reason) => {
                let origin = held.prior.unchanged();
                return match prepared.store.release(held, origin) {
                    Ok(_) => Err(reason),
                    Err(released) => Err(release_failed(released)),
                };
            }
        }
    }
    let zigbuild_cache_bypassed = apply_exec_zigbuild_cache(invocation, &mut cargo);
    // Where this command's children put temporary files (oxide#136): an
    // inherited `TMPDIR` that is a writable directory on the pool device or
    // off the root and account-home devices is kept for every child; otherwise the command gets one
    // Oxide-owned directory inside the held slot. The choice is made before
    // any writer starts and published through the shared child environment.
    // The slot directory is the build directory's parent; a command whose
    // children can be given neither a qualified inherited directory nor an
    // owned one refuses here, before any writer starts, instead of leaving
    // them on the machine default this decision rejected.
    let chosen_temp = match held.build_dir.parent() {
        Some(slot_dir) => child_temp::choose(
            std::env::var_os("TMPDIR"),
            &prepared.store.payload,
            slot_dir,
            &child_temp::Identity {
                store_id: held.store_id.clone(),
                slot_id: held.slot_id.clone(),
                incarnation: held.incarnation.clone(),
                lease_id: held.lease_id().to_owned(),
            },
        ),
        None => Err("the held slot path has no directory".to_owned()),
    };
    let chosen_temp = match chosen_temp {
        Ok(chosen) => chosen,
        Err(reason) => {
            let origin = held.prior.unchanged();
            return match prepared.store.release(held, origin) {
                Ok(_) => Err(reason),
                Err(released) => Err(release_failed(released)),
            };
        }
    };
    chosen_temp.apply(&mut cargo);
    let test_temp = crate::test_temp::apply(invocation, &chosen_temp, &mut cargo);
    // This command's result record is its own: a nested Oxide call must not
    // write to the same file.
    if cli::verifies(&invocation.command, &invocation.cargo_args) {
        cargo.env_remove(platform::RUN_RESULT_ENV);
    }
    // The owned directory is a lease property: release removes it after
    // positive writer closure, and a crash keeps it with the held slot.
    held.scratch = chosen_temp.owned();
    if prepared.run {
        cargo.stdout(Stdio::piped());
    }
    waits.print_completion("slot ready");
    if let (true, Some(queued)) = (budget::has_events(), waits.admission_queue_wait()) {
        eprintln!("oxide: admission queue wait {} ns", queued.as_nanos());
    }
    // The last check before the launch attempt: an already-observed expiry
    // forbids starting a primary child.
    if budget::admission_expired() {
        let origin = held.prior.unchanged();
        return match stop_after_release(prepared.store.release(held, origin)) {
            Ok(code) => Ok(Step::Exit(code)),
            Err(reason) => Err(reason),
        };
    }
    let may_produce_executables = !matches!(invocation.command.as_str(), "check" | "clippy");
    let kache_build = prepared.kache.as_ref().and_then(|kache| {
        if kache_active && !zigbuild_cache_bypassed && !prepared.exec {
            cargo_prune::prepare_kache(&held, &kache.program)
        } else {
            None
        }
    });
    let prune_session = timing::timed(Phase::Prune, || {
        cargo_prune::prepare(&held, prepared.store.control(), may_produce_executables)
    });
    Ok(Step::Continue((
        held,
        PreparedPrimary {
            cargo,
            chosen_temp,
            zigbuild_cache_bypassed,
            inherited_wrapper,
            wrapper_policy,
            test_temp,
            prune_session,
            kache_build,
            kache_hint,
            kache_active,
            kache_retried_after,
            kache_disabled,
        },
    )))
}

fn execute_primary_group<'session>(
    prepared: &PreparedInvocation,
    invocation: &Invocation,
    mut held: store::Lease,
    binding: outputs::OutputBinding,
    primary: &mut PreparedPrimary,
    joined: Option<&'session JoinedSession>,
) -> Result<Step<(store::Lease, PrimaryExecution<'session>)>, String> {
    let setup = timing::span(Phase::ChildSetup);
    // oxide#164: a tool's own directory that is not a profile member (the
    // nextest `target/nextest` or llvm-cov analogue) stays a real local
    // directory, and is reported once. This is a bounded observation of ONE
    // directory — the real target's direct entries, before the writer starts
    // and after its group closes — with no recursion, no payload walk, no link
    // followed and no new authority. It belongs to the receipt-derived
    // PROFILE-MEMBER layout only: a Cargo-only command, an unconverted,
    // ephemeral, whole-target or detached checkout, a modelled command and an
    // explicit `--output` declaration all keep their shipped stderr.
    let reports_tool_directories =
        outputs::tool_notice_applies(prepared.derives_from_receipt, prepared.planned.as_ref());
    let target_entries_before = reports_tool_directories
        .then(|| outputs::target_entries(&prepared.key.checkout))
        .flatten();
    let mut budget_stop = process::Stop::with_session(joined);
    let relay = joined.and_then(JoinedSession::relay);
    let yields_permit = SUPPORTED && prepared.exec && (joined.is_none() || relay.is_some());
    let session_span = timing::span(Phase::Session);
    let broker = budget_stop.check_session().and_then(|()| {
        let root = primary.chosen_temp.path();
        let command = &mut primary.cargo;
        if !yields_permit {
            return SessionBroker::for_child(root, command);
        }
        let mode = PermitMode::BorrowRequired;
        match relay {
            Some(relay) => SessionBroker::for_permits(root, command, mode, relay),
            None => {
                SessionBroker::for_permits(root, command, mode, prepared.store.exec_permits(&held))
            }
        }
        .map(Some)
    });
    drop(session_span);
    let artifacts = cargo_lock::Artifacts::before_spawn(
        &prepared.key.checkout,
        invocation,
        prepared.key.graph.as_ref(),
    );
    if budget::admission_expired() {
        drop(broker);
        drop(binding);
        let origin = held.prior.unchanged();
        return stop_after_release(prepared.store.release(held, origin)).map(Step::Exit);
    }
    let mut broker = match broker {
        Ok(broker) => broker,
        Err(error) => {
            drop(binding);
            let origin = held.prior.unchanged();
            return Err(release_error_after(
                prepared.store.release(held, origin),
                error,
            ));
        }
    };
    let mut watchdog = Some(prepared.store.watchdog());
    let started_group = prepared
        .store
        .mark_spawning(&held)
        .map_err(Unstarted::Record)
        .and_then(|()| {
            let started = SystemTime::now();
            timing::timed(Phase::Spawn, || process::start_group(&mut primary.cargo))
                .map(|group| (group, started))
                .map_err(Unstarted::Spawn)
        });
    let (mut group, build_started) = match started_group {
        Ok(started) => started,
        Err(error) => {
            let slot = held.slot_id.clone();
            // A shell's convention for a tool Oxide could not start: 127 not
            // found, 126 not runnable. Anything else is an internal failure.
            let code = match &error {
                Unstarted::Spawn(spawn) if prepared.exec => {
                    if spawn.kind() == std::io::ErrorKind::NotFound {
                        127
                    } else {
                        126
                    }
                }
                _ => 1,
            };
            let origin = held.prior.unchanged();
            // The terminal event is emitted whichever way the release ends,
            // and the code it records is the one this invocation returns.
            let released = release_and_emit(
                prepared.store.release(held, origin),
                Terminal {
                    outcome: budget::Outcome::SpawnFailure,
                    child: None,
                    execution_started: None,
                    drain: budget::Drain::NotReached,
                    exit_code: code,
                    lease: None,
                },
            );
            let also_failed = released.map_or_default(|released| {
                format!("; releasing slot {slot} also failed: {released}")
            });
            return match error {
                Unstarted::Record(error) => Err(format!("{error}{also_failed}")),
                Unstarted::Spawn(error) if prepared.exec => {
                    summary::eprint_error(&format!(
                        "could not start {}: {error}{also_failed}",
                        wrapper::shown(&invocation.tool[0].to_string_lossy())
                    ));
                    Ok(Step::Exit(code))
                }
                Unstarted::Spawn(error) => {
                    Err(format!("could not start Cargo: {error}{also_failed}"))
                }
            };
        }
    };
    // Report Cargo-level waits after lease admission.
    let _artifact_watch = artifacts.map(|locks| locks.watch(group.id));
    let _cache_watch = cargo_lock::home_of(&primary.cargo).map(|home| {
        cargo_lock::Watch::start(
            group.id,
            cargo_lock::package_cache(&home),
            "this command's Cargo",
            Duration::ZERO,
        )
    });
    // The execution window arms once here, at the observed start. A start
    // after the admission deadline is recorded truthfully and stopped at
    // once: it never receives a fresh usable interval.
    let started = Instant::now();
    let execution_started = Some(started);
    budget::arm_execution(
        started,
        if prepared.exec {
            budget::Phase::ExecTool
        } else {
            budget::Phase::PrimaryCargo
        },
    );
    let armed = if yields_permit {
        Ok(())
    } else {
        arm_broker(broker.as_mut())
    };
    // The binding mutex is released only once this command is recorded as
    // running, so no peer can repoint the link between the check and Cargo.
    let marked = prepared.store.mark_running(&held, group.id).and(armed);
    drop(binding);
    let marked = marked.and_then(|()| {
        if yields_permit {
            prepared.store.yield_exec_permit(&mut held)?;
            arm_broker(broker.as_mut())?;
        }
        Ok(())
    });
    drop(setup);
    let running = timing::span(Phase::Child);
    // Set only when the group could not be recorded and was stopped here: the
    // bounded stop's own verdict on closure replaces the waits below.
    let mut unrecorded_closed = None;
    let outcome = match marked {
        Ok(()) if prepared.run => {
            collect_run(&mut group, invocation, watchdog.as_mut(), &mut budget_stop)
        }
        Ok(()) => match watchdog.as_mut() {
            Some(watchdog) => process::wait_leader_watched(&mut group, watchdog, &mut budget_stop)
                .map(|status| (status, None, true)),
            None => process::wait_leader_budgeted(&mut group, &mut budget_stop)
                .map(|status| (status, None, true)),
        },
        Err(error) => {
            // Startup did not settle; stop the group with bounded escalation.
            unrecorded_closed = Some(process::stop_unrecorded(&mut group));
            Err(error)
        }
    };
    drop(running);
    let closing = timing::span(Phase::GroupClosure);
    // Release only after positive closure. A watchdog that cannot confirm
    // the stopped group closed leaves the lease held and the record naming
    // the group, so a later command recovers it once the group is empty.
    let closed = match unrecorded_closed {
        Some(true) => Some(Instant::now()),
        Some(false) => None,
        None => oxide_storage::release_trace::phase("cargo group closure", || {
            match (watchdog.as_mut(), &outcome) {
                (Some(_), Ok((None, _, _))) => None,
                (Some(watchdog), _) => {
                    process::wait_group_empty_watched(group.id, watchdog, &mut budget_stop)
                }
                (None, _) => process::wait_group_empty_budgeted(group.id, &mut budget_stop),
            }
        }),
    };
    let closed_build =
        (closed.is_some() && unrecorded_closed.is_none()).then(|| cargo_prune::ClosedBuild {
            started: build_started,
            ended: SystemTime::now(),
        });
    drop(closing);
    // oxide#494: read the shim's incomplete-response sentinel now that the
    // whole group is observed closed, so every compiler invocation had its
    // say. The file is removed either way; without a summary there is no
    // hint to attach, so an unconfirmed closure just drops the observation.
    let kache_hint_hit = take_kache_hint_hit(primary.kache_hint.as_deref());
    let stopped = watchdog.as_ref().filter(|watchdog| watchdog.stopped());
    if let Some(watchdog) = stopped {
        report_stop(watchdog, group.id, closed, &prepared.store.payload);
    }
    if closed.is_none() {
        if let Some(origin) = budget::origin() {
            budget::report_stop(origin);
        }
        budget::finished(
            budget::Outcome::UnconfirmedClosure,
            outcome.as_ref().ok().and_then(|(status, _, _)| *status),
            execution_started,
            budget::Drain::NotReached,
            budget::Lease::Held,
            1,
        );
        if stopped.is_some_and(Watchdog::removal) {
            prepared.store.quarantine_lost(
                &held,
                &format!("Cargo group {} did not close after KILL", group.id),
            )?;
            return Ok(Step::Exit(1));
        }
        summary::eprint_error(&format!(
            "could not confirm Cargo group {} closed after the stop; slot {} stays held, and a later oxide command recovers it once the group is empty",
            group.id, held.slot_id
        ));
        return Ok(Step::Exit(1));
    }
    let outcome = outcome.and_then(|result| {
        if budget::origin().is_none() {
            budget_stop.check_session()?;
        }
        Ok(result)
    });
    // Closing the broker joins its thread and removes its socket directory.
    timing::timed(Phase::Session, || drop(broker));
    Ok(Step::Continue((
        held,
        PrimaryExecution {
            outcome,
            execution_started,
            closed_build,
            budget_stop,
            watchdog,
            target_entries_before,
            kache_hint_hit,
        },
    )))
}

fn arm_broker(broker: Option<&mut SessionBroker>) -> Result<(), String> {
    if let Some(broker) = broker {
        broker
            .arm(budget::execution_deadline())
            .map_err(|error| format!("cannot publish the Oxide session deadline: {error}"))?;
    }
    Ok(())
}

fn short_program_name(program: &str) -> String {
    Path::new(program)
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or(program)
        .to_owned()
}

/// A unique per-command path for the Kache incomplete-response sentinel
/// (oxide#494). The file is never pre-created: only the shim creates it, and
/// only when its compiler output carries Kache's message. A leaked path from
/// a killed command is one empty file under the temp directory at worst.
fn kache_hint_path() -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nonce = NEXT.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    std::env::temp_dir().join(format!(
        ".oxide-kache-hint-{}-{nanos}-{nonce}",
        std::process::id()
    ))
}

/// Whether the shim saw Kache's incomplete-response message during this
/// command: the sentinel exists. Removes the file either way.
fn take_kache_hint_hit(hint: Option<&Path>) -> bool {
    hint.is_some_and(|sentinel| {
        let seen = sentinel.exists();
        let _ = std::fs::remove_file(sentinel);
        seen
    })
}

fn build_cache_summary(
    prepared: &PreparedInvocation,
    primary: &PreparedPrimary,
) -> OwnedCacheSummary {
    if primary.zigbuild_cache_bypassed {
        let wrapper_note = wrapper::summary(primary.wrapper_policy, &primary.inherited_wrapper);
        return OwnedCacheSummary::Disabled {
            reason: "disabled (zigbuild target not explicit or ambiguous)".to_owned(),
            wrapper_note,
        };
    }
    if let Some(reason) = &primary.kache_disabled {
        let wrapper_note = wrapper::summary(primary.wrapper_policy, &primary.inherited_wrapper);
        return OwnedCacheSummary::Disabled {
            reason: reason.clone(),
            wrapper_note,
        };
    }
    if primary.kache_active {
        if let Some(kache) = &prepared.kache {
            return OwnedCacheSummary::Kache {
                program: kache.program.clone(),
                store: kache.cache.clone(),
                retried_after: primary.kache_retried_after.clone(),
            };
        }
    }
    let wrapper_note = wrapper::summary(primary.wrapper_policy, &primary.inherited_wrapper);
    match &prepared.kache_outcome {
        Some(KacheOutcome::Off(reason)) => OwnedCacheSummary::Off {
            reason: reason.clone(),
            wrapper_note,
        },
        Some(KacheOutcome::NotInstalled) | None => OwnedCacheSummary::NotInstalled { wrapper_note },
        Some(KacheOutcome::InheritedOptIn) => {
            let name = match &primary.inherited_wrapper {
                wrapper::Inherited::Named { program, .. } => Some(short_program_name(program)),
                _ => None,
            };
            OwnedCacheSummary::Unqualified {
                name,
                warning: wrapper_note.unwrap_or_default(),
            }
        }
        Some(KacheOutcome::Disabled(reason)) => OwnedCacheSummary::Disabled {
            reason: reason.clone(),
            wrapper_note,
        },
    }
}

fn successful_run_target<'a>(execution: &'a PrimaryExecution<'_>) -> Option<&'a RunProgram> {
    let Ok((Some(status), Some(Ok(target)), _)) = &execution.outcome else {
        return None;
    };
    if status.success()
        && !execution.watchdog.as_ref().is_some_and(Watchdog::stopped)
        && budget::origin().is_none()
        && process::received_signal().is_none()
    {
        Some(target)
    } else {
        None
    }
}

#[allow(
    clippy::cast_precision_loss,
    reason = "Summary timing is displayed in rounded milliseconds"
)]
fn finish_released_invocation(
    custody: ProgramCustody<'_>,
    summary: &SummaryContext<'_>,
    execution: PrimaryExecution<'_>,
    record: Option<Box<platform::LocalRecord>>,
    snapshot: Option<Snapshot>,
    trash: &mut TrashSettler<'_>,
) -> Result<u8, String> {
    let stopped = execution
        .watchdog
        .as_ref()
        .filter(|watchdog| watchdog.stopped());
    let successful = execution.cargo_succeeded();
    let store = custody.store;
    let slot = custody.held.slot_id.clone();
    let execution_started = custody.execution_started;
    let child_temp = custody.child_temp;
    // The release happens here, but its failure never ends the invocation
    // before the terminal event: the event is emitted below with the code this
    // command returns, and the release error travels after it.
    let finished_status = execution
        .outcome
        .as_ref()
        .ok()
        .and_then(|(status, _, _)| *status);
    let release = custody.finish_and_release(successful, finished_status);
    let deferred = release == Ok(store::ReleaseDisposition::Deferred);
    // The slot and its permit are back before non-blocking trash closeout,
    // which concerns another root and never delays this command or other
    // builds (oxide#390, oxide#438).
    trash.finish();
    // A failed wait or a missing status is this command's own error, reported
    // after its terminal record rather than past it. The non-zero-exit
    // observation is kept for the incomplete-response hint below (oxide#494).
    let child_failed = execution
        .outcome
        .as_ref()
        .ok()
        .and_then(|(status, _, _)| *status)
        .is_some_and(|status| !status.success());
    let outcome = execution.outcome.and_then(|(status, executable, drained)| {
        let status = status.ok_or_else(|| "Cargo ended without a status".to_owned())?;
        Ok((status, executable, drained))
    });
    let (status, executable, drained) = match outcome {
        Ok(parts) => parts,
        Err(reason) => return Err(release_error_after(release, reason)),
    };
    let mut retired = false;
    let flush = if store.backend == Backend::ApfsVolume {
        match store.last_flush() {
            Some(flush) if flush.slot_id == summary.slot => match flush.micros {
                Some(micros) => Some(summary::FlushSummary::Flushed { micros }),
                None if flush.lost => Some(summary::FlushSummary::Lost),
                None => {
                    retired = true;
                    Some(summary::FlushSummary::Failed)
                }
            },
            _ => None,
        }
    } else {
        None
    };
    print_summary(summary, flush);
    // oxide#494: the lease summary is already printed, so a failed child
    // whose compiler output carried Kache's incomplete-response message
    // gets one hint line after it. The shim only reports while Oxide's own
    // Kache shim wrapped the compilers, and a success never hints. Oxide
    // never retries automatically.
    if summary.kache_active && execution.kache_hint_hit && child_failed {
        summary::eprint_warning(wrapper::KACHE_INCOMPLETE_HINT);
    }
    if let Some(origin) = budget::origin() {
        budget::report_stop(origin);
    }
    // The code this command returns is settled before the budget event is
    // reported, so the event and the exit status always agree. `stopped` is a
    // reserve stop: an ordinary failed command, never a success.
    let mut code = process::exit_code(status);
    if stopped.is_some() {
        code = code.max(1);
    }
    let run = summary.invocation.command == "run";
    // A signal that arrived while Cargo ran ends this command, and a `run`
    // never launches its program afterwards.
    let interrupted = (run && status.success())
        .then(process::received_signal)
        .flatten();
    if let Some(signal) = interrupted {
        code = process::signal_exit_code(signal);
    }
    let code = budget::exit_code(code);
    let recorded = record.map(|record| (record, recorded_outcome(status, stopped.is_some())));
    let released = release_and_emit(
        release,
        Terminal {
            outcome: if budget::origin() == Some(budget::Origin::Admission) {
                budget::Outcome::AdmissionDeadline
            } else if budget::origin() == Some(budget::Origin::Execution) {
                budget::Outcome::ExecutionDeadline
            } else if status.code() == Some(0) {
                budget::Outcome::ChildExit
            } else if std::os::unix::process::ExitStatusExt::signal(&status).is_some() {
                budget::Outcome::ChildSignal
            } else {
                budget::Outcome::ChildExit
            },
            child: Some(status),
            execution_started,
            drain: if drained {
                budget::Drain::Complete
            } else {
                budget::Drain::Gapped
            },
            exit_code: code,
            lease: retired.then_some(budget::Lease::Retired),
        },
    );
    if let Some(released) = released {
        return Err(format!(
            "releasing slot {slot} failed after Cargo ran: {released}"
        ));
    }
    if let Some((record, outcome)) = recorded {
        if let Err(error) = record.finish(outcome, execution_started) {
            if code == 0 {
                return Err(error);
            }
            summary::eprint_error(&error);
        }
    }
    // A latched budget stop (an expired window) ends the command the same way:
    // the program is never launched after it.
    if stopped.is_some() || interrupted.is_some() || budget::origin().is_some() {
        return Ok(code);
    }
    if !run || !status.success() {
        return Ok(code);
    }
    if budget::has_execution() && budget::origin().is_none() {
        // A bounded `run` never reaches the release-then-exec hand-off.
        summary::eprint_error("error: no bounded run target was recorded");
        return Ok(101);
    }
    match executable.unwrap_or_else(|| Err("no run target was recorded".to_owned())) {
        Ok(target) => {
            // A signal that arrived after Cargo's status was reported still
            // ends the command instead of launching a program nobody asked
            // for any more.
            if let Some(signal) = process::received_signal() {
                return Ok(process::signal_exit_code(signal));
            }
            if snapshot.is_some() && deferred {
                return Err(format!(
                    "slot {slot} release was deferred; the program did not start"
                ));
            }
            let original = snapshot
                .as_ref()
                .map_or(target.program.as_path(), Snapshot::original);
            let mut command = snapshot
                .as_ref()
                .map_or_else(|| Command::new(original), Snapshot::command);
            command.args(&summary.invocation.program_args);
            child_temp.apply(&mut command);
            if let Some(snapshot) = &snapshot {
                snapshot.apply_temp(&mut command);
            }
            // Keep Cargo's loader paths rooted at the published artifact.
            if let Err(error) =
                identity::apply_run_environment(&mut command, original, &target.manifest)
            {
                summary::eprint_warning(&format!(
                    "warning: {error}; the program runs without Cargo's full run environment"
                ));
            }
            // A signal can arrive while the post-build environment queries run.
            if let Some(signal) = process::received_signal() {
                return Ok(process::signal_exit_code(signal));
            }
            print_timing();
            if let Some(snapshot) = snapshot {
                return snapshot.run(command);
            }
            let error = std::os::unix::process::CommandExt::exec(&mut command);
            Err(format!(
                "could not execute {}: {error}",
                target.program.display()
            ))
        }
        Err(message) => {
            summary::eprint_error(&format!("error: {message}"));
            Ok(101)
        }
    }
}

/// `run` without a `--bin`/`--example` builds only what `cargo run` would run.
/// This asks Cargo for metadata, so it happens after the budget clock exists
/// and is bounded by the admission window.
fn pick_run_target(invocation: &mut Invocation) -> Result<Option<u8>, String> {
    if invocation.command != "run" || cli::run_selection(&invocation.cargo_args).is_some() {
        return Ok(None);
    }
    match identity::run_pick(
        CARGO,
        None,
        invocation.manifest_path.as_deref(),
        invocation.package.as_deref(),
    )? {
        RunPick::Bin(name) => {
            invocation
                .cargo_args
                .splice(1..1, [OsString::from("--bin"), OsString::from(name)]);
            Ok(None)
        }
        RunPick::Ambiguous(names) => {
            eprintln!(
                "error: `cargo run` could not determine which binary to run. Use the `--bin` option to specify a binary, or the `default-run` manifest key.\navailable binaries: {}",
                names.join(", ")
            );
            Ok(Some(101))
        }
        RunPick::Unresolved => Ok(None),
    }
}

/// Latch and report an admission-budget stop before any primary child starts.
///
/// `lease` is what became of this command's slot: [`budget::Lease::Released`]
/// when none was taken yet, and otherwise the state its release left behind,
/// so the terminal record never claims a slot went back when it did not.
pub(crate) fn stop_for_admission(lease: budget::Lease) -> u8 {
    budget::latch(budget::Origin::Admission);
    budget::report_stop(budget::Origin::Admission);
    budget::finished(
        budget::Outcome::AdmissionDeadline,
        None,
        None,
        budget::Drain::NotReached,
        lease,
        124,
    );
    124
}

/// What `oxide status` shows as an exec holder: `exec <program>`, escaped
/// and bounded to one line.
fn exec_label(tool: &[OsString]) -> Option<String> {
    let program = tool.first()?;
    Some(format!(
        "exec {}",
        wrapper::shown(&program.to_string_lossy())
    ))
}

/// The tool's standard input: a terminal stays with Oxide, because the
/// tool's own process group is in the background and a terminal read would
/// stop it. Anything else (a pipe, a file, nothing) passes through.
#[allow(unsafe_code, reason = "Calls libc isatty")]
fn exec_stdin() -> Stdio {
    // SAFETY: isatty only inspects descriptor 0.
    if unsafe { libc::isatty(0) } == 1 {
        Stdio::null()
    } else {
        Stdio::inherit()
    }
}

/// The lease state a finished release reports: `Released` only when the
/// release proved the slot went back, `Held` for a deferred one.
fn release_lease_state(disposition: store::ReleaseDisposition) -> budget::Lease {
    match disposition {
        store::ReleaseDisposition::Released => budget::Lease::Released,
        store::ReleaseDisposition::Deferred => budget::Lease::Held,
    }
}

/// What one terminal budget record reports besides the lease state.
#[derive(Clone, Copy)]
struct Terminal {
    outcome: budget::Outcome,
    child: Option<ExitStatus>,
    execution_started: Option<Instant>,
    drain: budget::Drain,
    exit_code: u8,
    /// A lease state this command's own outcome decides (a retired slot),
    /// used instead of the release's disposition.
    lease: Option<budget::Lease>,
}

/// Emit the invocation's one terminal budget event.
fn emit_terminal(lease: budget::Lease, terminal: Terminal) {
    budget::finished(
        terminal.outcome,
        terminal.child,
        terminal.execution_started,
        terminal.drain,
        terminal.lease.unwrap_or(lease),
        terminal.exit_code,
    );
}

/// Emit the invocation's one terminal budget event for a release that just
/// happened, and return the release's own error when it failed.
///
/// The lease state is the release's own disposition: `Released` only when the
/// release proved the slot went back, `Held` for a deferred or failed one. The
/// event is emitted before the error is looked at, so no release path can
/// `?`-return past it.
fn release_and_emit(
    release: Result<store::ReleaseDisposition, String>,
    terminal: Terminal,
) -> Option<String> {
    let lease = match &release {
        Ok(disposition) => release_lease_state(*disposition),
        Err(_) => budget::Lease::Held,
    };
    emit_terminal(lease, terminal);
    release.err()
}

/// Stop for the admission window after releasing the held slot, recording
/// what the release left behind. A failed release ends the command as an
/// internal error instead, and its record says the slot stays held.
fn stop_after_release(release: Result<store::ReleaseDisposition, String>) -> Result<u8, String> {
    match release {
        Ok(disposition) => Ok(stop_for_admission(release_lease_state(disposition))),
        Err(reason) => Err(release_failed(reason)),
    }
}

/// Keep the caller's own outcome after a release; a failed release becomes
/// this command's error, with the terminal record it deserves. The `?` this
/// backs can therefore never skip the event.
fn release_ok(release: Result<store::ReleaseDisposition, String>) -> Result<(), String> {
    match release {
        Ok(_) => Ok(()),
        Err(reason) => Err(release_failed(reason)),
    }
}

/// An error that ends the invocation after its lease was released: emit the
/// one terminal record (`internal_error` with the release's lease state and
/// exit code 1) and keep the release's own error beside the caller's.
fn release_error_after(
    release: Result<store::ReleaseDisposition, String>,
    error: String,
) -> String {
    let released = release_and_emit(
        release,
        Terminal {
            outcome: budget::Outcome::InternalError,
            child: None,
            execution_started: None,
            drain: budget::Drain::NotReached,
            exit_code: 1,
            lease: None,
        },
    );
    match released {
        None => error,
        Some(released) => format!("{error}; the release also failed: {released}"),
    }
}

/// Report a release that failed outside a stop: the terminal record says the
/// slot stays held with exit code 1, matching the error this command returns.
fn release_failed(reason: String) -> String {
    emit_terminal(
        budget::Lease::Held,
        Terminal {
            outcome: budget::Outcome::InternalError,
            child: None,
            execution_started: None,
            drain: budget::Drain::NotReached,
            exit_code: 1,
            lease: None,
        },
    );
    reason
}

fn fail_unstarted(custody: ProgramCustody<'_>, error: String) -> Result<u8, String> {
    let slot = custody.held.slot_id.clone();
    let execution_started = custody.execution_started;
    let released = release_and_emit(
        custody.finish_and_release(false, None),
        Terminal {
            outcome: budget::Outcome::SpawnFailure,
            child: None,
            execution_started,
            drain: budget::Drain::NotReached,
            exit_code: 1,
            lease: None,
        },
    );
    match released {
        None => Err(error),
        Some(release) => Err(format!(
            "{error}; releasing slot {slot} also failed: {release}"
        )),
    }
}

/// Run a program that still needs the held lease, as `oxide exec`
/// runs a tool: its own process group, the record naming that group (so a
/// crash leaves the slot held until the group is empty), signals forwarded,
/// the removable pool's removal watchdog polled, and the slot released only
/// after the group is observed empty. A removal stop whose group cannot be
/// confirmed closed quarantines the slot as unknown custody.
fn run_owned_program(
    custody: ProgramCustody<'_>,
    target: OwnedProgram<'_>,
    budget_stop: &mut process::Stop<'_>,
    trash: &mut TrashSettler<'_>,
) -> Result<u8, String> {
    let program = timing::span(Phase::Program);
    let mut command = Command::new(target.program);
    command.args(target.args).env(
        "CARGO_MANIFEST_DIR",
        target.manifest.parent().unwrap_or(Path::new("")),
    );
    custody.child_temp.apply(&mut command);
    if let Err(error) =
        identity::apply_run_environment(&mut command, target.program, target.manifest)
    {
        summary::eprint_warning(&format!(
            "warning: {error}; the program runs without Cargo's full run environment"
        ));
    }
    let broker = budget_stop.check_session().and_then(|()| {
        let mut broker = SessionBroker::for_child(custody.child_temp.path(), &mut command)?;
        arm_broker(broker.as_mut())?;
        Ok(broker)
    });
    let broker = match broker {
        Ok(broker) => broker,
        Err(error) => return fail_unstarted(custody, error),
    };
    if let Err(error) = custody.store.mark_spawning(&custody.held) {
        return fail_unstarted(custody, error);
    }
    // A program on the internal disk is never stopped for host free space.
    let mut watchdog = match custody.store.backend {
        Backend::ApfsVolume => Some(custody.store.watchdog()),
        Backend::DirectoryBudget => None,
    };
    let (mut group, foreground) = match process::start_foreground_group(&mut command) {
        Ok(started) => started,
        Err(error) => {
            return fail_unstarted(
                custody,
                format!("could not execute {}: {error}", target.program.display()),
            )
        }
    };
    budget::program_started();
    if let Err(error) = custody.store.mark_running(&custody.held, group.id) {
        // The group never recorded as running. It is stopped with a bounded
        // escalation; the lease is released only once the group is confirmed
        // empty, and otherwise stays held for a later command to recover.
        let closed = process::stop_unrecorded(&mut group);
        drop(foreground);
        if !closed {
            budget::finished(
                budget::Outcome::UnconfirmedClosure,
                None,
                custody.execution_started,
                budget::Drain::NotReached,
                budget::Lease::Held,
                1,
            );
            return Err(format!(
                "{error}; program group {} did not close after KILL, so slot {} stays held",
                group.id, custody.held.slot_id
            ));
        }
        let slot = custody.held.slot_id.clone();
        let released = release_and_emit(
            ProgramCustody {
                origin: None,
                ..custody
            }
            .finish_and_release(false, None),
            Terminal {
                outcome: budget::Outcome::InternalError,
                child: None,
                execution_started: custody.execution_started,
                drain: budget::Drain::NotReached,
                exit_code: 1,
                lease: None,
            },
        );
        return Err(match released {
            None => error,
            Some(released) => format!("{error}; releasing slot {slot} also failed: {released}"),
        });
    }
    let status = match watchdog.as_mut() {
        Some(watchdog) => process::wait_leader_watched(&mut group, watchdog, budget_stop)?,
        None => process::wait_leader_budgeted(&mut group, budget_stop)?,
    };
    let closed = oxide_storage::release_trace::phase("run group closure", || {
        match (watchdog.as_mut(), status) {
            (Some(_), None) => None,
            (Some(watchdog), Some(_)) => {
                process::wait_group_empty_watched(group.id, watchdog, budget_stop)
            }
            (None, _) => process::wait_group_empty_budgeted(group.id, budget_stop),
        }
    });
    drop(foreground);
    drop(broker);
    drop(program);
    let stopped = watchdog.as_ref().filter(|watchdog| watchdog.stopped());
    if let Some(watchdog) = stopped {
        report_stop(watchdog, group.id, closed, &custody.store.payload);
    }
    if closed.is_none() {
        if let Some(origin) = budget::origin() {
            budget::report_stop(origin);
        }
        budget::finished(
            budget::Outcome::UnconfirmedClosure,
            status,
            custody.execution_started,
            budget::Drain::NotReached,
            budget::Lease::Held,
            1,
        );
        // Only a removable volume's removal stop is unknown custody worth a
        // quarantine. An internal pool keeps the lease held, and the record
        // names the group, so a later command recovers it once it is empty.
        if stopped.is_some_and(Watchdog::removal) {
            custody.store.quarantine_lost(
                &custody.held,
                &format!("run program group {} did not close after KILL", group.id),
            )?;
            return Ok(1);
        }
        summary::eprint_error(&format!(
            "could not confirm program group {} closed after the stop; slot {} stays held, and a later oxide command recovers it once the group is empty",
            group.id, custody.held.slot_id
        ));
        return Ok(1);
    }
    if budget::origin().is_none() {
        if let Err(error) = budget_stop.check_session() {
            return Err(release_error_after(
                custody.finish_and_release(false, None),
                error,
            ));
        }
    }
    // Cargo already succeeded before `run_owned_program` launched the built binary.
    let prune_successful =
        stopped.is_none() && budget::origin().is_none() && process::received_signal().is_none();
    let execution_started = custody.execution_started;
    let slot = custody.held.slot_id.clone();
    // The release runs before the code is settled, but its failure never
    // suppresses the terminal event: the code this command returns and the
    // event always agree, and the release's own error is preserved.
    let release = custody.finish_and_release(prune_successful, status);
    // As for any other command, non-blocking trash closeout follows the
    // release.
    trash.finish();
    if let Some(origin) = budget::origin() {
        budget::report_stop(origin);
    }
    let code = status.map_or(1, process::exit_code);
    let code = if stopped.is_some() { code.max(1) } else { code };
    let code = budget::exit_code(code);
    let released = release_and_emit(
        release,
        Terminal {
            outcome: if budget::origin().is_some() {
                budget::Outcome::ExecutionDeadline
            } else if status.is_some_and(|status| {
                std::os::unix::process::ExitStatusExt::signal(&status).is_some()
            }) {
                budget::Outcome::ChildSignal
            } else {
                budget::Outcome::ChildExit
            },
            child: status,
            execution_started,
            drain: budget::Drain::Complete,
            exit_code: code,
            lease: None,
        },
    );
    match released {
        None => Ok(code),
        Some(released) => Err(format!(
            "releasing slot {slot} failed after the program ran: {released}"
        )),
    }
}

/// One reserve-stop line, then a read-only capacity diagnostic for the same
/// filesystem once the stopped group has positively closed (oxide#130). An
/// unconfirmed closure, and a removable volume's own removal stop, probe
/// nothing: the diagnostic runs after writers are closed, never during
/// polling.
pub(crate) fn report_stop(
    watchdog: &Watchdog,
    group: i32,
    closed: Option<Instant>,
    payload: &Path,
) {
    summary::eprint_error(&watchdog.report(group, closed));
    if closed.is_none() || watchdog.removal() {
        return;
    }
    if let Some(note) = capacity::diagnose(payload) {
        summary::eprint_note(&note);
    }
}

/// Why the leased child did not start.
enum Unstarted {
    /// Recording the spawn failed; nothing was started.
    Record(String),
    /// The program could not be started.
    Spawn(std::io::Error),
}

/// Why a leased command ends before its Cargo runs.
enum Stop {
    /// A signal received while waiting.
    Signal(i32),
    /// The gate's metadata call hit the command's own lock refusal; Cargo's
    /// message is printed and this is its exit code.
    Cargo(u8),
    /// The admission window closed before a slot was granted (oxide#140).
    Admission,
}

/// Lease a slot and run the freshness gate. Cargo never runs on a slot the
/// gate cannot vouch for: a slot holding another checkout's content goes back
/// to that checkout unchanged and is excluded from further sharing attempts by
/// this command; this checkout's own untrusted or unreadable slot is evicted.
/// If no remaining compatible idle slot passes the gate (or Cargo itself is
/// unverified), the command builds cold. A `--locked` or `--frozen` lock
/// refusal is the command's own failure: the slot goes back unchanged and the
/// command ends as plain Cargo would.
struct LeaseGrants {
    remaining: u8,
    share: bool,
    excluded_shared: std::collections::BTreeSet<u64>,
    reserved: Option<Arc<store::HostPermit>>,
    /// The wait for Cargo's package-cache lock, before leasing and in the
    /// freshness probe together.
    cache_wait: CacheWait,
    metadata_probe: freshness::MetadataProbe,
}

impl LeaseGrants {
    fn new() -> Self {
        Self {
            // The twelve project slots a refused command can try plus one
            // cold fallback (oxide#118, oxide#177).
            remaining: u8::try_from(store::PROJECT_SLOT_CAP + 1)
                .expect("project slot cap fits in u8"),
            share: true,
            excluded_shared: std::collections::BTreeSet::new(),
            reserved: None,
            cache_wait: CacheWait::new(budget::admission_deadline()),
            metadata_probe: freshness::MetadataProbe::default(),
        }
    }

    fn taken(&mut self) {
        self.remaining -= 1;
    }

    /// The last grant was given back unrefused, so it does not count. The
    /// cache wait bounds how often this happens.
    fn returned(&mut self) {
        self.remaining += 1;
    }

    /// End the command with the package-cache lock report. No slot is held.
    fn cache_lock_stop<T>(&self, report: String) -> Result<Result<T, Stop>, String> {
        if self.cache_wait.has_deadline() {
            summary::eprint_error(&report);
            return Ok(Err(Stop::Admission));
        }
        Err(report)
    }
}

/// Give back a slot whose Cargo never started, with its record unchanged. One
/// that holds another checkout's build (`foreign`) stays that checkout's.
fn give_back(
    store: &store::Store,
    mut held: store::Lease,
    foreign: Option<PathBuf>,
) -> Result<(), String> {
    if held.shared_from.is_none() {
        held.shared_from = foreign;
    }
    if held.shared_from.is_some() {
        return store.unshare(held);
    }
    let origin = held.prior.unchanged();
    store.release(held, origin).map(drop)
}

fn lease_with_gate(
    request: &LeaseRequest<'_>,
    waits: &mut store::WaitAccounting,
    grants: &mut LeaseGrants,
) -> Result<Result<(store::Lease, Gate), Stop>, String> {
    // A refusal leaves this checkout without a record, so the next lease tries
    // another compatible idle slot (excluding refused records) or allocates a
    // new or evicted slot. At most one grant per project slot plus one cold
    // fallback (oxide#118, oxide#177).
    let mut retry = None;
    while grants.remaining > 0 {
        // Wait outside admission and without holding a slot while another
        // process holds Cargo's package-cache lock exclusively (oxide#521).
        if let Ok(home) = crate::cargo_home::resolve() {
            let lock = cargo_lock::package_cache(&home);
            let cache = cargo_lock::wait_before_lease(
                &lock,
                &mut grants.cache_wait,
                process::received_signal,
                || {
                    retry.as_ref().map_or(Ok(()), |ticket| {
                        request.store.set_retry_blocked(ticket, true)
                    })
                },
            );
            let cache = match cache {
                Err(_) if budget::admission_expired() => return Ok(Err(Stop::Admission)),
                Err(_) if let Some(signal) = process::received_signal() => {
                    return Ok(Err(Stop::Signal(signal)));
                }
                other => other?,
            };
            match cache {
                cargo_lock::PreLeaseOutcome::Clear => {}
                cargo_lock::PreLeaseOutcome::Interrupted(signal) => {
                    return Ok(Err(Stop::Signal(signal)));
                }
                cargo_lock::PreLeaseOutcome::TimedOut(report) => {
                    return grants.cache_lock_stop(report);
                }
            }
        }
        let reserved = grants.reserved.take();
        let admission = match (request.joined, reserved.as_deref()) {
            (_, Some(permit)) => Admission::Reserved(permit),
            (Some(joined), None) => Admission::Joined(joined),
            (None, None) => Admission::Independent(retry.take()),
        };
        let acquired = request.store.acquire_excluding(
            request.key,
            request.profile,
            grants.share,
            &grants.excluded_shared,
            request.label,
            waits,
            admission,
        );
        drop(reserved);
        let mut held = match acquired? {
            Acquired::Lease(held) => held,
            Acquired::Interrupted(signal) => return Ok(Err(Stop::Signal(signal))),
            Acquired::AdmissionExpired => return Ok(Err(Stop::Admission)),
        };
        grants.taken();
        let refusal = timing::timed(Phase::Freshness, || {
            freshness::prepare(
                &request.key.checkout,
                &held.build_dir,
                &held.prior,
                request.resolution,
                &mut grants.cache_wait,
                &mut grants.metadata_probe,
            )
        });
        // Taken just now, or left on this checkout's record by a command
        // that died before Cargo.
        let foreign = held.prior.foreign(&request.key.checkout);
        let reason = match refusal {
            Ok(gate) => {
                // First get a usable slot, then compete for the host permit.
                // Taking it before the checkout's output binding lock lets
                // any current permit holder finish starting.
                if let Some(joined) = request.joined.filter(|_| request.label.is_none()) {
                    if let Err(stop) = timing::timed(Phase::PermitBorrow, || joined.borrow()) {
                        let origin = held.prior.unchanged();
                        release_ok(request.store.release(held, origin))?;
                        return match stop {
                            BorrowStop::Admission => Ok(Err(Stop::Admission)),
                            BorrowStop::Signal(signal) => Ok(Err(Stop::Signal(signal))),
                            BorrowStop::Failed(error) => Err(error),
                        };
                    }
                }
                if let Some(note) = gate.disabled_notice() {
                    request
                        .store
                        .warn_without_freshness(&held, &request.key.checkout, note);
                }
                return Ok(Ok((held, gate)));
            }
            Err(Refusal::Unvouched(reason)) => reason,
            // Another process holds Cargo's package-cache lock, and every slot
            // sharing this Cargo home waits on it: report the lock and end the
            // command instead of trying the next slot.
            Err(Refusal::CacheLock(report)) => {
                give_back(request.store, held, foreign)?;
                return grants.cache_lock_stop(report);
            }
            // The probe waits behind a long holder: let other commands use
            // the slot, and wait for the lock before the next lease.
            Err(Refusal::ReturnSlot) => {
                retry = held.retry_ticket.take();
                give_back(request.store, held, foreign)?;
                grants.returned();
                continue;
            }
            Err(Refusal::Lock { code, message }) => {
                eprint!("{message}");
                give_back(request.store, held, foreign)?;
                return Ok(Err(Stop::Cargo(code)));
            }
        };
        if held.shared_from.is_some() || foreign.is_some() {
            grants.excluded_shared.insert(held.record_id());
            if freshness::verified_cargo().is_err() {
                grants.share = false;
            }
            let next_step = if grants.share {
                "trying another slot"
            } else {
                "building cold"
            };
            summary::eprint_warning(&format!(
                "freshness gate refused another checkout's slot ({reason}); {next_step}"
            ));
            if held.shared_from.is_none() {
                held.shared_from = foreign;
            }
        } else {
            grants.share = false;
            summary::eprint_warning(&format!(
                "freshness gate cannot vouch for slot {} ({reason}); evicting it and building cold",
                held.slot_id
            ));
        }
        retry = request.store.refuse_for_retry(
            held,
            grants.remaining > 0
                && !budget::admission_expired()
                && process::received_signal().is_none(),
        )?;
    }
    Err("the freshness gate kept refusing slots".to_owned())
}

/// The program `run` built and the package manifest it belongs to.
#[derive(Clone, Debug, Eq, PartialEq)]
struct RunProgram {
    program: PathBuf,
    manifest: PathBuf,
}

type RunTarget = Result<RunProgram, String>;

/// `run`: wait for the build while reading Cargo's JSON for the executable.
fn collect_run(
    group: &mut process::Group,
    invocation: &Invocation,
    mut watchdog: Option<&mut Watchdog>,
    budget_stop: &mut process::Stop<'_>,
) -> Result<(Option<ExitStatus>, Option<RunTarget>, bool), String> {
    let stdout = group
        .child
        .stdout
        .take()
        .ok_or("Cargo stdout was not captured")?;
    let (sender, receiver) = mpsc::channel::<String>();
    let reader = std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            if sender.send(line).is_err() {
                break;
            }
        }
    });
    let selection = cli::run_selection(&invocation.cargo_args);
    let mut found: Vec<(String, PathBuf, PathBuf)> = Vec::new();
    let mut status = None;
    let mut closed = false;
    // A closed stdout (a caller that went away, a full pipe) must not panic
    // while this command holds the lease: stop forwarding and keep draining,
    // so Cargo still gets its stdout read and its group still closes.
    let mut forwarding = invocation.json_messages;
    while status.is_none() || !closed {
        // Freeze A2 item 6 order, with the drain slice first: the line read is
        // the only wait here, and the leader is harvested immediately after it
        // and before any latch decision. A child that exited during the slice
        // is this iteration's natural outcome, never a controlled stop. Once
        // the child is reaped and its stream settled, the loop ends before the
        // deadline is even looked at; a still-running leader or an open drain
        // can still be stopped.
        match receiver.recv_timeout(Duration::from_millis(20)) {
            Ok(line) => {
                if forwarding && writeln!(std::io::stdout().lock(), "{line}").is_err() {
                    forwarding = false;
                }
                if let Some(artifact) = run_artifact(&line, selection.as_deref()) {
                    if !found.iter().any(|known| known.1 == artifact.1) {
                        found.push(artifact);
                    }
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => closed = true,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        if status.is_none() {
            status = group
                .child
                .try_wait()
                .map_err(|error| format!("could not wait for Cargo: {error}"))?;
        }
        process::forward_pending(group.id);
        if status.is_some() && closed {
            // The child exited and its stream settled in this iteration:
            // nothing is left that a deadline could stop or a signal could end.
            break;
        }
        if budget_stop.poll(group.id) {
            // A stopped drain is reported as such, never as a settled stream.
            return Ok((None, None, false));
        }
        if let Some(watchdog) = watchdog.as_deref_mut() {
            watchdog.poll(group.id);
            if status.is_none() && watchdog.gave_up() {
                return Ok((None, None, false));
            }
        }
    }
    // The reader reported end-of-file before the loop ended, so joining it is
    // bounded; a stopped drain returned above without joining.
    let _ = reader.join();
    let _ = std::io::stdout().flush();
    let target = match found.len() {
        1 => {
            let (_, program, manifest) = found.remove(0);
            Ok(RunProgram { program, manifest })
        }
        0 => Err("the build produced no binary to run; pass --bin or --example".to_owned()),
        _ => {
            let names: Vec<&str> = found.iter().map(|(name, _, _)| name.as_str()).collect();
            Err(format!(
                "several binaries were built ({}); pass --bin <name>",
                names.join(", ")
            ))
        }
    };
    Ok((status, Some(target), closed))
}

/// A bin or example artifact with an executable, matching any selection.
fn run_artifact(line: &str, selection: Option<&str>) -> Option<(String, PathBuf, PathBuf)> {
    let message: serde_json::Value = serde_json::from_str(line).ok()?;
    if message["reason"] != "compiler-artifact" {
        return None;
    }
    let executable = message["executable"].as_str()?;
    let name = message["target"]["name"].as_str()?;
    let runnable = message["target"]["kind"]
        .as_array()?
        .iter()
        .any(|kind| matches!(kind.as_str(), Some("bin" | "example")));
    if !runnable || selection.is_some_and(|selected| selected != name) {
        return None;
    }
    let manifest = PathBuf::from(message["manifest_path"].as_str()?);
    Some((name.to_owned(), PathBuf::from(executable), manifest))
}

/// Print the post-build summary using the shared summary formatter.
///
/// It walks nothing: any recorded slot size is the library's reuse walk of that
/// exact slot generation, never a walk after release.
fn print_summary(ctx: &SummaryContext<'_>, flush: Option<summary::FlushSummary>) {
    let strategy = summary_strategy(ctx.invocation);
    let slot_size = leased_size(ctx.measured, ctx.warm);
    let wait = ctx.waits.summary_text();
    let admission_cost = oxide_storage::lease::admission_cost::take_summary();
    let removable_payload =
        (ctx.store.backend == Backend::ApfsVolume).then_some(ctx.store.payload.as_path());
    summary::eprint_local(&summary::LocalSummary {
        profile: ctx.invocation.profile.label(),
        no_dep_debug: ctx.invocation.no_dep_debug,
        strategy,
        slot: ctx.slot,
        warm: ctx.warm,
        elapsed: ctx.started.elapsed(),
        wait: wait.as_deref(),
        cache: ctx.cache.as_summary(),
        outputs: ctx.outputs.as_summary(),
        freshness_note: ctx.freshness_note.as_deref(),
        zigbuild_glibc: ctx.zigbuild_glibc,
        requested_platform: ctx.requested_platform,
        slot_size: &slot_size,
        budget_mib: ctx.store.command_budget() / MIB,
        backend_tag: ctx.store.backend.tag(),
        removable_payload,
        temp_note: &ctx.temp_note,
        temp_warning: ctx.temp_warning.as_deref(),
        permanent_fallback: ctx.permanent_fallback,
        admission_cost: admission_cost.as_deref(),
        flush,
    });
}

/// How a local run's `RunResult` states what happened.
fn recorded_outcome(status: ExitStatus, reserve_stop: bool) -> RunOutcome {
    use std::os::unix::process::ExitStatusExt;
    if reserve_stop {
        return RunOutcome::Infrastructure {
            stage: RunStage::Running,
            reason: "Oxide stopped the command for free space or a removed drive".to_owned(),
        };
    }
    match budget::origin() {
        Some(budget::Origin::Execution) => RunOutcome::BudgetExpired,
        Some(budget::Origin::Admission) => RunOutcome::Cancelled,
        None if process::received_signal().is_some() => RunOutcome::Cancelled,
        None => match status.code() {
            Some(code) => RunOutcome::Exited { code },
            None => RunOutcome::Signalled {
                signal: status.signal().unwrap_or_default(),
            },
        },
    }
}

/// Describe whether a leased invocation only builds, runs built code, or is
/// an external tool whose behavior Oxide cannot classify.
pub(crate) fn summary_strategy(invocation: &Invocation) -> &'static str {
    let subcommand = invocation
        .cargo_args
        .get(1)
        .and_then(|argument| argument.to_str())
        .filter(|argument| !argument.starts_with('-'));
    match invocation.command.as_str() {
        "run" | "test" | "bench" | "exec" => "build+execute",
        "check" | "build" | "clippy" | "doc" | "rustc" | "rustdoc" | "fix" => "build",
        "nextest" => match cli::nextest_build_subcommand(&invocation.cargo_args) {
            Some("run") => "build+execute",
            Some("list" | "archive") => "build",
            _ => "tool",
        },
        "llvm-cov" => match subcommand {
            None | Some("test" | "run" | "nextest") => "build+execute",
            Some("report" | "show") => "build",
            _ => "tool",
        },
        "miri" => match subcommand {
            Some("run" | "test") => "build+execute",
            _ => "tool",
        },
        _ => "tool",
    }
}

/// An acquisition without a walk has no fresh size, even on warm reuse.
pub(crate) fn leased_size(measured: Option<&ReuseMeasurement>, warm: bool) -> String {
    match measured {
        Some(measured) => format!(
            "slot {} was {} MiB when leased",
            measured.slot_id,
            measured.unique_allocated_bytes / MIB
        ),
        None if !warm => "new slot".to_owned(),
        None => "slot size unknown".to_owned(),
    }
}

/// The hidden detached trash-settle worker, dispatched before any other work in
/// `main`.
pub const SETTLE_TRASH: &str = "__oxide-settle-trash";

/// Run the detached idle-eviction trash settler when invoked as
/// `oxide __oxide-settle-trash <pool>`.
///
/// Serialized per pool by a non-blocking exclusive lock on
/// `oxide-managed/trash-settle.lock`. Never holds the pool lock, admission
/// lock, any slot lock, or any Barge root hold while deleting trash.
pub fn hidden_trash_settle() -> Option<u8> {
    let mut args = std::env::args_os().skip(1);
    if args.next()? != SETTLE_TRASH {
        return None;
    }
    let Some(pool) = args.next().map(PathBuf::from) else {
        return Some(2);
    };
    if args.next().is_some() || !pool.is_absolute() {
        return Some(2);
    }
    let Ok(Some(_worker_lock)) = oxide_storage::lease::managed::try_lock_trash_worker(&pool) else {
        return Some(0);
    };
    #[cfg(debug_assertions)]
    record_trash_worker_pid_for_tests();
    #[cfg(debug_assertions)]
    hold_trash_for_tests();
    let mut diagnostics = Vec::new();
    for pass in 0..2 {
        match oxide_storage::lease::managed::settle_pending_evictions(&pool) {
            Ok(messages) => diagnostics.extend(messages),
            Err(error) => {
                diagnostics.push(format!(
                    "an evicted idle slot's trash could not be settled: {error}"
                ));
                break;
            }
        }
        if pass == 0 && !oxide_storage::lease::managed::has_pending_evictions_or_trash(&pool) {
            break;
        }
    }
    if !diagnostics.is_empty() {
        oxide_storage::lease::managed::record_trash_diagnostics(&pool, &diagnostics);
    }
    Some(0)
}

fn print_trash_diagnostics(pool: &Path) {
    for message in oxide_storage::lease::managed::take_trash_diagnostics(pool) {
        summary::eprint_warning(&message);
    }
}

/// Hands off the Barge trash of idle slots this command evicted, and of any an
/// earlier command left, to a detached worker process with the pool, admission,
/// slot, and permit locks released (oxide#324, oxide#390, oxide#438).
///
/// The admission commits the decision (the root leaves the ledger) under its
/// pool lock and records it durably in `oxide-managed/idle-evictions.json`.
/// Barge's eviction (rechecking the marker, hold, and pin and renaming into
/// `.trash/`) runs in a detached `__oxide-settle-trash` worker without ever
/// extending this command's exit wall time. Any kept-trash or sweep-failure
/// diagnostics are persisted in `oxide-managed/trash-settle-diagnostics.json`
/// and printed by the next command. If the worker crashes or a signal
/// interrupts this command, the durable record and Barge `.trash/` stay on disk
/// and the next command resumes them.
struct TrashSettler<'a> {
    pool: PathBuf,
    child: Option<std::process::Child>,
    finished: bool,
    /// The outer session this command joined, whose borrowed permit goes back
    /// at closeout.
    joined: Option<&'a JoinedSession>,
}

impl<'a> TrashSettler<'a> {
    /// Drain any diagnostics left by an earlier detached worker and resume any
    /// pending evictions or Barge trash without blocking this command.
    fn start(pool: PathBuf, joined: Option<&'a JoinedSession>) -> Self {
        print_trash_diagnostics(&pool);
        let mut settler = Self {
            pool,
            child: None,
            finished: false,
            joined,
        };
        settler.spawn_if_pending();
        settler
    }

    /// Hand off any evictions committed by this command's admission to a
    /// detached worker while Cargo runs.
    fn kick(&mut self) {
        self.spawn_if_pending();
    }

    fn spawn_if_pending(&mut self) {
        if let Some(child) = self.child.as_mut() {
            if child.try_wait().ok().flatten().is_some() {
                self.child = None;
            } else {
                return;
            }
        }
        if !oxide_storage::lease::managed::has_pending_evictions_or_trash(&self.pool) {
            return;
        }
        self.child = spawn_detached_worker(SETTLE_TRASH, &self.pool);
    }

    /// Non-blocking closeout: return any borrowed permit, reap a worker that
    /// already finished, hand off any remaining pending evictions when not
    /// interrupted, and detach without waiting. Idempotent so `Drop` after an
    /// explicit `finish()` is a no-op.
    fn finish(&mut self) {
        self.finish_while(|| process::received_signal().is_some() || budget::origin().is_some());
    }

    /// [`Self::finish`] skipping any new spawn when `interrupted` reports that
    /// this command is already ending (signal or latched budget stop).
    fn finish_while(&mut self, interrupted: impl Fn() -> bool) {
        if self.finished {
            return;
        }
        self.finished = true;
        if let Some(joined) = self.joined {
            joined.return_permit();
        }
        let _timing = timing::span(Phase::Trash);
        if let Some(child) = self.child.as_mut() {
            if child.try_wait().ok().flatten().is_some() {
                self.child = None;
            }
        }
        print_trash_diagnostics(&self.pool);
        if !interrupted() && self.child.is_none() {
            self.spawn_if_pending();
        }
        // Detach without waiting: dropping `std::process::Child` leaves the
        // detached worker running to completion in its own session.
        self.child = None;
    }
}

impl Drop for TrashSettler<'_> {
    /// Every return path of a command runs non-blocking closeout so a borrowed
    /// permit is returned and any pending eviction is handed off.
    fn drop(&mut self) {
        self.finish();
    }
}

/// Collect open file descriptors above stderr that lack `FD_CLOEXEC`, so the
/// detached trash worker never inherits Barge holds, budget-event pipes, or
/// parent harness descriptors.
#[allow(unsafe_code, reason = "Calls libc fcntl(F_GETFD)")]
fn inheritable_fds_above_stderr() -> Vec<libc::c_int> {
    let mut fds = Vec::new();
    let fd_dir = if cfg!(target_os = "macos") {
        "/dev/fd"
    } else {
        "/proc/self/fd"
    };
    let check_fd = |fd: libc::c_int, out: &mut Vec<libc::c_int>| {
        if fd <= 2 {
            return;
        }
        // SAFETY: `F_GETFD` only queries descriptor flags and never mutates state.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        if flags != -1 && (flags & libc::FD_CLOEXEC) == 0 {
            out.push(fd);
        }
    };
    if let Ok(entries) = std::fs::read_dir(fd_dir) {
        for entry in entries.flatten() {
            if let Some(fd) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse::<libc::c_int>().ok())
            {
                check_fd(fd, &mut fds);
            }
        }
    } else {
        for fd in 3..1024 {
            check_fd(fd, &mut fds);
        }
    }
    fds
}

/// Spawn a detached Oxide worker with null stdio,
/// its own session (`setsid`), and all inheritable fds > 2 closed.
#[allow(
    unsafe_code,
    reason = "Uses pre_exec with async-signal-safe setsid/close"
)]
pub(crate) fn spawn_detached_worker(verb: &str, path: &Path) -> Option<std::process::Child> {
    use std::os::unix::process::CommandExt;

    let exe = std::env::current_exe().ok()?;
    let close_fds = inheritable_fds_above_stderr();
    let mut command = Command::new(exe);
    command
        .arg(verb)
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: `setsid` and `close` are async-signal-safe POSIX calls, and
    // `close_fds` is a pre-allocated slice of descriptor numbers captured before
    // `fork`.
    unsafe {
        command.pre_exec(move || {
            libc::setsid();
            for &fd in &close_fds {
                libc::close(fd);
            }
            Ok(())
        });
    }
    command.spawn().ok()
}

/// Debug builds only: when `OXIDE_TEST_TRASH_WORKER_PID` is set, record the
/// detached worker's PID after it takes the per-pool worker lock so a test can
/// observe or SIGKILL it mid-handoff.
#[cfg(debug_assertions)]
fn record_trash_worker_pid_for_tests() {
    let Some(path) = std::env::var_os("OXIDE_TEST_TRASH_WORKER_PID").map(PathBuf::from) else {
        return;
    };
    let tmp = path.with_extension("pid.tmp");
    if std::fs::write(&tmp, format!("{}\n", std::process::id())).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

/// Debug builds only: while the file `OXIDE_TEST_TRASH_HOLD` names exists, the
/// settle worker waits before its pass, so a test can keep a deletion
/// outstanding for as long as it needs.
#[cfg(debug_assertions)]
fn hold_trash_for_tests() {
    let Some(hold) = std::env::var_os("OXIDE_TEST_TRASH_HOLD").map(PathBuf::from) else {
        return;
    };
    while hold.exists() {
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn barge_slot_requires_both_nonempty_variables() {
        use super::slot_vars;
        use std::ffi::OsString;
        for (work, cache, expected) in [
            (None, None, false),
            (Some("work"), None, false),
            (None, Some("cache"), false),
            (Some(""), Some("cache"), false),
            (Some("work"), Some(""), false),
            (Some("work"), Some("cache"), true),
        ] {
            assert_eq!(
                slot_vars(work.map(OsString::from), cache.map(OsString::from)).is_some(),
                expected
            );
        }
    }

    use super::*;
    use std::collections::HashMap;
    use std::ffi::OsStr;

    #[test]
    fn summary_strategy_classifies_leased_commands_and_tools() {
        for (command, args, expected) in [
            ("run", &[][..], "build+execute"),
            ("test", &[][..], "build+execute"),
            ("exec", &[][..], "build+execute"),
            ("bench", &[][..], "build+execute"),
            ("check", &[][..], "build"),
            ("build", &[][..], "build"),
            ("clippy", &[][..], "build"),
            ("doc", &[][..], "build"),
            ("rustc", &[][..], "build"),
            ("rustdoc", &[][..], "build"),
            ("fix", &[][..], "build"),
            ("nextest", &["run"][..], "build+execute"),
            ("nextest", &["r"][..], "build+execute"),
            ("nextest", &["list"][..], "build"),
            (
                "nextest",
                &["archive", "--archive-file", "a.tar.zst"][..],
                "build",
            ),
            ("nextest", &["--profile", "ci", "run"][..], "build+execute"),
            ("llvm-cov", &[][..], "build+execute"),
            ("llvm-cov", &["--workspace"][..], "build+execute"),
            ("llvm-cov", &["--html"][..], "build+execute"),
            ("llvm-cov", &["test"][..], "build+execute"),
            ("llvm-cov", &["run"][..], "build+execute"),
            ("llvm-cov", &["nextest"][..], "build+execute"),
            ("llvm-cov", &["report"][..], "build"),
            ("llvm-cov", &["show"][..], "build"),
            ("miri", &["run"][..], "build+execute"),
            ("miri", &["test"][..], "build+execute"),
            ("nextest", &["unknown"][..], "tool"),
            ("unclassified-tool", &[][..], "tool"),
        ] {
            let args = args.iter().map(OsString::from).collect::<Vec<_>>();
            let invocation = cli::parse_leased(command, &args).unwrap();
            assert_eq!(
                summary_strategy(&invocation),
                expected,
                "{command} {args:?}"
            );
        }
    }

    #[test]
    fn no_dep_debug_config_reaches_cargo_before_trailing_args() {
        for (command, given, before, after) in [
            ("check", &[][..], &["check"][..], &[][..]),
            ("build", &[], &["build"], &[]),
            (
                "clippy",
                &["--", "-Dwarnings"],
                &["clippy"],
                &["--", "-Dwarnings"],
            ),
            ("doc", &[], &["doc"], &[]),
            ("bench", &[], &["bench", "--profile", "dev"], &[]),
            ("nextest", &["run"], &["nextest", "run"], &[]),
            (
                "test",
                &["--", "--exact", cli::NO_DEP_DEBUG],
                &["test"],
                &["--", "--exact", cli::NO_DEP_DEBUG],
            ),
            (
                "run",
                &["--", cli::NO_DEP_DEBUG],
                &["build", "--message-format=json-render-diagnostics"],
                &[],
            ),
        ] {
            let given = [cli::NO_DEP_DEBUG]
                .into_iter()
                .chain(given.iter().copied())
                .map(OsString::from)
                .collect::<Vec<_>>();
            let invocation = cli::parse_leased(command, &given).unwrap();
            let cargo = cargo_build_command(&invocation);
            let expected = before
                .iter()
                .copied()
                .chain(["--config", r#"profile.dev.package."*".debug=0"#])
                .chain(after.iter().copied())
                .collect::<Vec<_>>();
            assert_eq!(cargo.get_args().collect::<Vec<_>>(), expected, "{command}");
            if command == "run" {
                assert_eq!(invocation.program_args, [cli::NO_DEP_DEBUG]);
            }
        }
    }

    #[test]
    fn lease_grant_limit_is_retained_across_admission_passes() {
        let mut grants = LeaseGrants::new();
        assert!(grants.share);
        for _ in 0..store::PROJECT_SLOT_CAP {
            grants.taken();
        }
        grants.share = false;
        assert_eq!(grants.remaining, 1);
        grants.taken();
        assert_eq!(grants.remaining, 0);
        assert!(!grants.share);
    }

    #[allow(unsafe_code, reason = "Uses POSIX pipe or terminal descriptors")]
    fn event_pipe() -> (std::fs::File, std::fs::File) {
        use std::os::fd::FromRawFd;
        let mut fds = [0_i32; 2];
        // SAFETY: two valid output slots.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        // SAFETY: both descriptors are ours and valid.
        unsafe {
            libc::fcntl(fds[0], libc::F_SETFL, libc::O_NONBLOCK);
            libc::fcntl(fds[1], libc::F_SETFL, libc::O_NONBLOCK);
            libc::fcntl(fds[0], libc::F_SETFD, libc::FD_CLOEXEC);
            libc::fcntl(fds[1], libc::F_SETFD, libc::FD_CLOEXEC);
            (
                std::fs::File::from_raw_fd(fds[0]),
                std::fs::File::from_raw_fd(fds[1]),
            )
        }
    }

    fn drain_event_records(reader: &mut std::fs::File) -> Vec<serde_json::Value> {
        use std::io::Read;
        let mut text = String::new();
        let mut chunk = [0_u8; 1024];
        for _ in 0..50 {
            match reader.read(&mut chunk) {
                Ok(0) => break,
                Ok(read) => text.push_str(&String::from_utf8_lossy(&chunk[..read])),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("{error}"),
            }
        }
        text.lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect()
    }

    /// Regression: the spawn-failure path released the lease with `?` before
    /// `budget::finished`, so a failing release ended the invocation with no
    /// terminal event at all. The event is emitted first, the release error is
    /// preserved, and the lease is reported held.
    #[test]
    #[allow(unsafe_code, reason = "Calls libc getuid")]
    fn a_failed_release_still_emits_the_terminal_budget_event() {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::PermissionsExt;

        // SAFETY: getuid has no preconditions.
        if unsafe { libc::getuid() } == 0 {
            return; // The superuser can write in a read-only directory.
        }
        let (mut reader, writer) = event_pipe();
        budget::clear();
        budget::install(budget::Options {
            admission: None,
            execution: None,
            events: Some(writer.as_raw_fd()),
        })
        .expect("a clock");
        let (root, store, key) = store::tests::private_lease_fixture();
        let held = store::tests::acquire_fixture_lease(&store, &key);
        let chosen = child_temp::Chosen::Inherited(crate::test_fixture::temp_dir());
        let custody = ProgramCustody {
            store: &store,
            held,
            origin: None,
            execution_started: None,
            child_temp: &chosen,
            prune_session: None,
            kache_build: None,
            closed_build: None,
        };
        // A control directory the caller cannot write makes the release's
        // final state write fail after the child never started.
        let control = store.pool.join(oxide_storage::lease::MANAGED_NAME);
        std::fs::set_permissions(&control, std::fs::Permissions::from_mode(0o500))
            .expect("read-only control");
        let result = fail_unstarted(custody, "could not start the program".to_owned());
        std::fs::set_permissions(&control, std::fs::Permissions::from_mode(0o700))
            .expect("restore control");
        let error = result.expect_err("the release failure is preserved");
        assert!(error.contains("could not start the program"), "{error}");
        assert!(error.contains("also failed"), "{error}");
        let records = drain_event_records(&mut reader);
        assert!(
            records.iter().any(|record| record["event"] == "finished"
                && record["outcome"] == "spawn_failure"
                && record["lease"] == "held"),
            "{records:?}"
        );
        budget::clear();
        std::fs::remove_dir_all(root).expect("remove own fixture");
    }

    /// Arm the budget with an event sink. The writer is returned too: the
    /// installed state holds only its descriptor, so it must outlive the event.
    fn install_event_sink() -> (std::fs::File, std::fs::File) {
        use std::os::fd::AsRawFd;
        let (reader, writer) = event_pipe();
        budget::clear();
        budget::install(budget::Options {
            admission: None,
            execution: None,
            events: Some(writer.as_raw_fd()),
        })
        .expect("a clock");
        (reader, writer)
    }

    fn finished_leases(mut reader: std::fs::File) -> Vec<String> {
        let records = drain_event_records(&mut reader);
        records
            .iter()
            .filter(|record| record["event"] == "finished")
            .filter_map(|record| record["lease"].as_str().map(str::to_owned))
            .collect()
    }

    /// Regression: a deferred release returns `Ok` from `Store::release` while
    /// keeping the lease held (owned scratch cleanup could not confirm
    /// closure), so treating every `Ok` as `released` emitted a false terminal
    /// event. Only a ledger without this lease proves the slot went back.
    #[test]
    fn a_deferred_release_is_reported_held() {
        let (reader, _writer) = install_event_sink();
        let (root, store, key) = store::tests::private_lease_fixture();
        let mut held = store::tests::acquire_fixture_lease(&store, &key);
        let slot_dir = held.build_dir.parent().expect("slot dir").to_path_buf();
        let scratch = child_temp::choose_with(
            None,
            &store.payload,
            &slot_dir,
            &child_temp::Identity {
                store_id: held.store_id.clone(),
                slot_id: held.slot_id.clone(),
                incarnation: held.incarnation.clone(),
                lease_id: held.lease_id().to_owned(),
            },
            4096,
        )
        .expect("the owned directory");
        let owned = scratch.owned().expect("owned directory");
        // Removing the ownership marker makes cleanup refuse, so the release
        // defers instead of handing the slot back.
        std::fs::remove_file(owned.path().join("owner")).expect("the marker");
        held.scratch = Some(owned.clone());
        let chosen = child_temp::Chosen::Inherited(crate::test_fixture::temp_dir());
        let custody = ProgramCustody {
            store: &store,
            held,
            origin: None,
            execution_started: None,
            child_temp: &chosen,
            prune_session: None,
            kache_build: None,
            closed_build: None,
        };
        let error = fail_unstarted(custody, "could not start the program".to_owned())
            .expect_err("the spawn failure is still an error");
        assert_eq!(error, "could not start the program");
        assert_eq!(finished_leases(reader), ["held"]);
        assert!(owned.path().is_dir(), "a deferred scratch is kept");
        budget::clear();
        std::fs::remove_dir_all(root).expect("remove own fixture");
    }

    /// The ordinary success: the release reports `Released`, so the terminal
    /// event says so. This keeps the deferred case from being "fixed" by
    /// labelling every spawn failure held.
    #[test]
    fn a_completed_release_is_reported_released() {
        let (reader, _writer) = install_event_sink();
        let (root, store, key) = store::tests::private_lease_fixture();
        let held = store::tests::acquire_fixture_lease(&store, &key);
        let chosen = child_temp::Chosen::Inherited(crate::test_fixture::temp_dir());
        let custody = ProgramCustody {
            store: &store,
            held,
            origin: None,
            execution_started: None,
            child_temp: &chosen,
            prune_session: None,
            kache_build: None,
            closed_build: None,
        };
        let error = fail_unstarted(custody, "could not start the program".to_owned())
            .expect_err("the spawn failure is still an error");
        assert_eq!(error, "could not start the program");
        assert_eq!(finished_leases(reader), ["released"]);
        budget::clear();
        std::fs::remove_dir_all(root).expect("remove own fixture");
    }

    /// The terminal record carries the code the invocation returns, so a tool
    /// that could not be started is reported 127 (not found) or 126 (not
    /// runnable) rather than a generic 1.
    #[test]
    fn the_spawn_failure_record_carries_the_code_the_command_returns() {
        let (mut reader, _writer) = install_event_sink();
        let (root, store, key) = store::tests::private_lease_fixture();
        let held = store::tests::acquire_fixture_lease(&store, &key);
        let origin = held.prior.unchanged();
        assert_eq!(
            release_and_emit(
                store.release(held, origin),
                Terminal {
                    outcome: budget::Outcome::SpawnFailure,
                    child: None,
                    execution_started: None,
                    drain: budget::Drain::NotReached,
                    exit_code: 127,
                    lease: None,
                },
            ),
            None
        );
        let records = drain_event_records(&mut reader);
        assert_eq!(records.len(), 1, "{records:?}");
        assert_eq!(records[0]["outcome"], "spawn_failure");
        assert_eq!(records[0]["lease"], "released");
        assert_eq!(records[0]["exit_code"], 127);
        budget::clear();
        std::fs::remove_dir_all(root).expect("remove own fixture");
    }

    /// Regression: `stop_for_admission` always reported `released`, so an
    /// admission stop after a deferred release claimed the slot went back
    /// while it was still held.
    #[test]
    fn an_admission_stop_reports_a_deferred_release_as_held() {
        let (reader, _writer) = install_event_sink();
        let (root, store, key) = store::tests::private_lease_fixture();
        let mut held = store::tests::acquire_fixture_lease(&store, &key);
        let slot_dir = held.build_dir.parent().expect("slot dir").to_path_buf();
        let scratch = child_temp::choose_with(
            None,
            &store.payload,
            &slot_dir,
            &child_temp::Identity {
                store_id: held.store_id.clone(),
                slot_id: held.slot_id.clone(),
                incarnation: held.incarnation.clone(),
                lease_id: held.lease_id().to_owned(),
            },
            4096,
        )
        .expect("the owned directory");
        let owned = scratch.owned().expect("owned directory");
        // Removing the ownership marker makes cleanup refuse, so the release
        // defers instead of handing the slot back.
        std::fs::remove_file(owned.path().join("owner")).expect("the marker");
        held.scratch = Some(owned.clone());
        let origin = held.prior.unchanged();
        assert_eq!(
            stop_after_release(store.release(held, origin)).expect("the admission stop"),
            124
        );
        assert_eq!(finished_leases(reader), ["held"]);
        budget::clear();
        std::fs::remove_dir_all(root).expect("remove own fixture");
    }

    /// The ordinary admission stop: the release reported `Released`, so the
    /// terminal record says so.
    #[test]
    fn an_admission_stop_reports_a_completed_release_as_released() {
        let (reader, _writer) = install_event_sink();
        let (root, store, key) = store::tests::private_lease_fixture();
        let held = store::tests::acquire_fixture_lease(&store, &key);
        let origin = held.prior.unchanged();
        assert_eq!(
            stop_after_release(store.release(held, origin)).expect("the admission stop"),
            124
        );
        assert_eq!(finished_leases(reader), ["released"]);
        budget::clear();
        std::fs::remove_dir_all(root).expect("remove own fixture");
    }

    /// A release that fails at an admission stop ends the command as an
    /// internal error whose record says the slot stays held; the stop is not
    /// reported as if the slot had gone back.
    #[test]
    #[allow(unsafe_code, reason = "Calls libc getuid")]
    fn a_failed_release_at_an_admission_stop_is_an_internal_error() {
        use std::os::unix::fs::PermissionsExt;

        // SAFETY: getuid has no preconditions.
        if unsafe { libc::getuid() } == 0 {
            return; // The superuser can write in a read-only directory.
        }
        let (mut reader, _writer) = install_event_sink();
        let (root, store, key) = store::tests::private_lease_fixture();
        let held = store::tests::acquire_fixture_lease(&store, &key);
        let origin = held.prior.unchanged();
        let control = store.pool.join(oxide_storage::lease::MANAGED_NAME);
        std::fs::set_permissions(&control, std::fs::Permissions::from_mode(0o500))
            .expect("read-only control");
        let result = stop_after_release(store.release(held, origin));
        std::fs::set_permissions(&control, std::fs::Permissions::from_mode(0o700))
            .expect("restore control");
        assert!(result.is_err(), "a failed release is not a stop");
        let records = drain_event_records(&mut reader);
        assert_eq!(records.len(), 1, "{records:?}");
        assert_eq!(records[0]["outcome"], "internal_error");
        assert_eq!(records[0]["lease"], "held");
        assert_eq!(records[0]["exit_code"], 1);
        budget::clear();
        std::fs::remove_dir_all(root).expect("remove own fixture");
    }

    #[test]
    fn leased_size_is_honest_without_a_walk() {
        assert_eq!(leased_size(None, true), "slot size unknown");
        assert_eq!(leased_size(None, false), "new slot");
    }

    fn environment(profile: Profile) -> HashMap<String, Option<String>> {
        let mut command = Command::new(CARGO);
        command.env("CARGO_PROFILE_DEV_BUILD_OVERRIDE_DEBUG", "full");
        apply_storage(
            &mut command,
            Path::new("/pool/slot/build"),
            Path::new("/work"),
            profile,
        );
        command
            .get_envs()
            .map(|(name, value)| {
                (
                    name.to_string_lossy().into_owned(),
                    value.map(OsStr::to_string_lossy).map(Into::into),
                )
            })
            .collect()
    }

    #[test]
    fn leased_children_get_the_dev_recipe() {
        let set = |value: &str| Some(Some(value.to_owned()));
        let quick = environment(Profile::Quick);
        assert_eq!(quick.get("CARGO_TARGET_DIR"), set("/work/target").as_ref());
        assert_eq!(
            quick.get("CARGO_PROFILE_DEV_DEBUG"),
            set("line-tables-only").as_ref()
        );
        // An outer debug command's build override never reaches quick.
        assert_eq!(
            quick.get("CARGO_PROFILE_DEV_BUILD_OVERRIDE_DEBUG"),
            Some(&None)
        );
        let debug = environment(Profile::Debug);
        assert_eq!(debug.get("CARGO_PROFILE_DEV_DEBUG"), set("full").as_ref());
        assert_eq!(
            debug.get("CARGO_PROFILE_DEV_BUILD_OVERRIDE_DEBUG"),
            set("full").as_ref()
        );
        let release = environment(Profile::Release);
        assert_eq!(release.get("CARGO_PROFILE_DEV_DEBUG"), None);
    }

    /// Closing out a `TrashSettler` never waits on a running worker, whether
    /// interrupted by a signal, a latched budget stop, or on normal exit.
    #[test]
    fn finish_detaches_without_waiting_on_signal_or_budget_stop() {
        for interrupted in [false, true] {
            let child = Command::new("/bin/sleep")
                .arg("3")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("a sleep child");
            let pid = i32::try_from(child.id()).expect("pid");
            let mut settler = TrashSettler {
                pool: PathBuf::from("/nonexistent-oxide-test-pool"),
                child: Some(child),
                finished: false,
                joined: None,
            };
            let started = Instant::now();
            settler.finish_while(|| interrupted);
            assert!(
                started.elapsed() < Duration::from_secs(1),
                "finish_while(interrupted={interrupted}) blocked on the worker"
            );
            assert!(settler.finished);
            assert!(
                settler.child.is_none(),
                "the still-running worker stays detached"
            );
            // Calling finish again (as Drop does after an explicit finish) is a no-op.
            settler.finish_while(|| false);
            assert!(settler.child.is_none());
            // Clean up the test sleep child so it doesn't linger.
            // SAFETY: `pid` is the child we just spawned.
            #[allow(unsafe_code, reason = "Clean up test sleep child")]
            unsafe {
                libc::kill(pid, libc::SIGKILL);
                let mut status = 0;
                libc::waitpid(pid, &raw mut status, 0);
            }
        }
    }

    fn budget_invocation() -> Invocation {
        Invocation {
            command: "run".to_owned(),
            profile: Profile::Quick,
            no_dep_debug: false,
            cargo_args: Vec::new(),
            program_args: Vec::new(),
            json_messages: false,
            manifest_path: None,
            target: None,
            targets: Vec::new(),
            explicit_profile: false,
            declared_outputs: Vec::new(),
            tool: Vec::new(),
            budget: budget::Options::default(),
            package: None,
            platform: None,
            run_result: None,
            glibc: None,
            artifacts: Vec::new(),
        }
    }

    #[test]
    fn collect_run_reports_a_natural_exit_that_lands_inside_the_drain_slice() {
        budget::clear();
        budget::install(budget::Options {
            admission: None,
            execution: Some(Duration::from_millis(1)),
            events: None,
        })
        .expect("a budget clock");
        budget::arm_execution(Instant::now(), budget::Phase::PrimaryCargo);
        std::thread::sleep(Duration::from_millis(10));
        // The deadline is already due when the drain starts. A child still
        // running when the first line-read slice ends is entitled to a stop, so
        // the natural exit must be observed before the drain begins. Waiting
        // here keeps the test deterministic under load (it was a 20 ms race).
        // The invariant checked below is the one this ordering guarantees: a
        // natural exit observed with a settled stream carries no latched
        // deadline.
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "exit 0"]).stdout(Stdio::piped());
        let mut group = process::start_group(&mut command).expect("a child");
        let exited = (0..500).any(|_| {
            let done = group.child.try_wait().ok().flatten().is_some();
            if !done {
                std::thread::sleep(Duration::from_millis(10));
            }
            done
        });
        assert!(exited, "the natural exit was not observed within 5 s");
        let mut stop = process::Stop::new();
        let (status, _target, drained) =
            collect_run(&mut group, &budget_invocation(), None, &mut stop).expect("a result");
        if status.and_then(|status| status.code()) == Some(0) && drained {
            assert_eq!(
                budget::origin(),
                None,
                "a natural exit observed after the slice must not become a 125 stop"
            );
        }
        budget::clear();
    }

    /// A settler with no outstanding deletion.
    fn idle_settler() -> TrashSettler<'static> {
        TrashSettler {
            pool: PathBuf::from("/nonexistent-oxide-test-pool"),
            child: None,
            finished: false,
            joined: None,
        }
    }

    fn lease_with_deferred_scratch(store: &Store, key: &SlotKey) -> (store::Lease, PathBuf) {
        let mut held = store::tests::acquire_fixture_lease(store, key);
        let slot_dir = held.build_dir.parent().expect("slot dir").to_path_buf();
        let scratch = child_temp::choose_with(
            None,
            &store.payload,
            &slot_dir,
            &child_temp::Identity {
                store_id: held.store_id.clone(),
                slot_id: held.slot_id.clone(),
                incarnation: held.incarnation.clone(),
                lease_id: held.lease_id().to_owned(),
            },
            4096,
        )
        .expect("the owned directory");
        let owned = scratch.owned().expect("owned directory");
        std::fs::remove_file(owned.path().join("owner")).expect("the marker");
        let owned_path = owned.path().to_path_buf();
        held.scratch = Some(owned);
        (held, owned_path)
    }

    #[test]
    fn finish_released_invocation_reports_deferred_release_as_held() {
        for deferred in [true, false] {
            let (reader, _writer) = install_event_sink();
            let (root, store, key) = store::tests::private_lease_fixture();
            let (held, owned_path) = if deferred {
                let (held, path) = lease_with_deferred_scratch(&store, &key);
                (held, Some(path))
            } else {
                (store::tests::acquire_fixture_lease(&store, &key), None)
            };
            let slot = held.slot_id.clone();
            let chosen = child_temp::Chosen::Inherited(crate::test_fixture::temp_dir());
            let mut invocation = budget_invocation();
            invocation.command = "check".to_owned();
            let waits = store::WaitAccounting::default();
            let summary = SummaryContext {
                store: &store,
                invocation: &invocation,
                slot: &slot,
                warm: false,
                measured: None,
                started: Instant::now(),
                waits: &waits,
                cache: OwnedCacheSummary::NotInstalled { wrapper_note: None },
                kache_active: false,
                outputs: OwnedOutputsSummary::TargetDir { verbose_note: None },
                freshness_note: None,
                zigbuild_glibc: None,
                requested_platform: None,
                temp_note: "temp: inherited /tmp".to_owned(),
                temp_warning: None,
                permanent_fallback: None,
            };
            let custody = ProgramCustody {
                store: &store,
                held,
                origin: None,
                execution_started: None,
                child_temp: &chosen,
                prune_session: None,
                kache_build: None,
                closed_build: None,
            };
            let status = Command::new("/bin/sh")
                .args(["-c", "exit 0"])
                .status()
                .unwrap();
            let execution = PrimaryExecution {
                outcome: Ok((Some(status), None, true)),
                execution_started: None,
                closed_build: None,
                budget_stop: process::Stop::new(),
                watchdog: None,
                target_entries_before: None,
                kache_hint_hit: false,
            };
            assert_eq!(
                finish_released_invocation(
                    custody,
                    &summary,
                    execution,
                    None,
                    None,
                    &mut idle_settler()
                )
                .unwrap(),
                0
            );
            let expected = if deferred { "held" } else { "released" };
            assert_eq!(finished_leases(reader), [expected]);
            if let Some(path) = owned_path {
                assert!(path.is_dir(), "a deferred scratch is kept");
            }
            budget::clear();
            std::fs::remove_dir_all(root).expect("remove own fixture");
        }
    }

    #[test]
    fn finished_child_keeps_its_status_when_release_times_out_and_admission_recovers() {
        use oxide_storage::lease::{managed::snapshot, set_admission_deadline, SlotOccupancy};

        for code in [0, 23] {
            let (mut reader, _writer) = install_event_sink();
            let (root, store, key) = store::tests::private_lease_fixture();
            let held = store::tests::acquire_fixture_lease(&store, &key);
            let slot = held.slot_id.clone();
            store.mark_spawning(&held).unwrap();
            let mut cargo = Command::new("/bin/sh");
            cargo.args(["-c", &format!("exit {code}")]);
            let mut group = process::start_group(&mut cargo).unwrap();
            store.mark_running(&held, group.id).unwrap();
            let status = process::wait_leader(&mut group).unwrap();
            assert!(process::group_empty(group.id));

            let pool_lock = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(store.pool.join("lock"))
                .unwrap();
            pool_lock.try_lock().unwrap();
            let chosen = child_temp::Chosen::Inherited(crate::test_fixture::temp_dir());
            let mut invocation = budget_invocation();
            invocation.command = "check".to_owned();
            let waits = store::WaitAccounting::default();
            let summary = SummaryContext {
                store: &store,
                invocation: &invocation,
                slot: &slot,
                warm: false,
                measured: None,
                started: Instant::now(),
                waits: &waits,
                cache: OwnedCacheSummary::NotInstalled { wrapper_note: None },
                kache_active: false,
                outputs: OwnedOutputsSummary::TargetDir { verbose_note: None },
                freshness_note: None,
                zigbuild_glibc: None,
                requested_platform: None,
                temp_note: "temp: inherited /tmp".to_owned(),
                temp_warning: None,
                permanent_fallback: None,
            };
            let custody = ProgramCustody {
                store: &store,
                held,
                origin: None,
                execution_started: None,
                child_temp: &chosen,
                prune_session: None,
                kache_build: None,
                closed_build: None,
            };
            let execution = PrimaryExecution {
                outcome: Ok((Some(status), None, true)),
                execution_started: None,
                closed_build: None,
                budget_stop: process::Stop::new(),
                watchdog: None,
                target_entries_before: None,
                kache_hint_hit: false,
            };
            set_admission_deadline(Some(Instant::now() + Duration::from_secs(1)));
            let result = finish_released_invocation(
                custody,
                &summary,
                execution,
                None,
                None,
                &mut idle_settler(),
            );
            set_admission_deadline(None);
            assert_eq!(result.unwrap(), code);
            let records = drain_event_records(&mut reader);
            let finished = records
                .iter()
                .filter(|record| record["event"] == "finished")
                .collect::<Vec<_>>();
            assert_eq!(finished.len(), 1, "{records:?}");
            assert_eq!(finished[0]["exit_code"], code);
            assert_eq!(finished[0]["lease"], "held");
            let view = snapshot(&store.pool).unwrap();
            assert_eq!(view.slots[0].slot_id, slot);
            assert_eq!(view.slots[0].state, SlotOccupancy::Held);

            drop(pool_lock);
            let recovered = store::tests::acquire_fixture_lease(&store, &key);
            assert_eq!(recovered.slot_id, slot);
            assert!(recovered.reused);
            store.release(recovered, None).unwrap();
            budget::clear();
            std::fs::remove_dir_all(root).expect("remove own fixture");
        }
    }

    #[test]
    fn run_owned_program_reports_deferred_release_as_held() {
        for deferred in [true, false] {
            let (reader, _writer) = install_event_sink();
            let (root, store, key) = store::tests::private_lease_fixture();
            let (held, owned_path) = if deferred {
                let (held, path) = lease_with_deferred_scratch(&store, &key);
                (held, Some(path))
            } else {
                (store::tests::acquire_fixture_lease(&store, &key), None)
            };
            let chosen = child_temp::Chosen::Inherited(crate::test_fixture::temp_dir());
            let custody = ProgramCustody {
                store: &store,
                held,
                origin: None,
                execution_started: None,
                child_temp: &chosen,
                prune_session: None,
                kache_build: None,
                closed_build: None,
            };
            let manifest = root.join("Cargo.toml");
            let args = [OsString::from("-c"), OsString::from("exit 0")];
            let mut stop = process::Stop::new();
            let code = run_owned_program(
                custody,
                OwnedProgram {
                    program: Path::new("/bin/sh"),
                    manifest: &manifest,
                    args: &args,
                },
                &mut stop,
                &mut idle_settler(),
            )
            .unwrap();
            assert_eq!(code, 0);
            let expected = if deferred { "held" } else { "released" };
            assert_eq!(finished_leases(reader), [expected]);
            if let Some(path) = owned_path {
                assert!(path.is_dir(), "a deferred scratch is kept");
            }
            budget::clear();
            std::fs::remove_dir_all(root).expect("remove own fixture");
        }
    }

    fn toolchain_installed_matching(toolchain: &str, version_prefix: &str) -> bool {
        Command::new("rustup")
            .args(["run", toolchain, "cargo", "-V"])
            .output()
            .is_ok_and(|output| {
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout).starts_with(version_prefix)
            })
    }

    fn clean_cargo_for(toolchain: &str, dir: &Path) -> Command {
        let mut command = Command::new(CARGO);
        command.current_dir(dir).env("RUSTUP_TOOLCHAIN", toolchain);
        command.env("CARGO_TERM_COLOR", "never");
        for name in [
            "CARGO_TARGET_DIR",
            "CARGO_BUILD_BUILD_DIR",
            "CARGO_BUILD_TARGET_DIR",
            "RUSTC_WRAPPER",
            "RUSTC_WORKSPACE_WRAPPER",
            "CARGO_BUILD_RUSTC_WRAPPER",
            "RUSTFLAGS",
            "CARGO_ENCODED_RUSTFLAGS",
            "CARGO_PROFILE_DEV_DEBUG",
            "CARGO_PROFILE_DEV_BUILD_OVERRIDE_DEBUG",
            "CARGO_PROFILE_DEBUG_DEBUG",
            "CARGO_PROFILE_DEBUG_BUILD_OVERRIDE_DEBUG",
            "CARGO_INCREMENTAL",
        ] {
            command.env_remove(name);
        }
        command
    }

    fn create_profile_probe_workspace(root: &Path, extra_app_toml: &str) -> (PathBuf, PathBuf) {
        let dep = root.join("dep");
        let app = root.join("app");
        let slot_build = root.join("slot/build");
        std::fs::create_dir_all(dep.join("src")).expect("dep src");
        std::fs::create_dir_all(app.join("src")).expect("app src");
        std::fs::create_dir_all(&slot_build).expect("slot build");
        std::fs::write(
            dep.join("Cargo.toml"),
            "[package]\nname = \"dep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .expect("dep manifest");
        std::fs::write(dep.join("src/lib.rs"), "pub fn value() -> u32 { 7 }\n").expect("dep lib");
        std::fs::write(
            app.join("Cargo.toml"),
            format!(
                "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\ndep = {{ path = \"../dep\" }}\n{extra_app_toml}"
            ),
        )
        .expect("app manifest");
        std::fs::write(app.join("build.rs"), "fn main() {}\n").expect("build script");
        std::fs::write(
            app.join("src/main.rs"),
            "fn main() { println!(\"{}\", dep::value()); }\n#[test]\nfn ok() { assert_eq!(dep::value(), 7); }\n",
        )
        .expect("app main");
        (app, slot_build)
    }

    fn rustc_line<'a>(stderr: &'a str, crate_name: &str) -> &'a str {
        let marker = format!("--crate-name {crate_name} ");
        stderr
            .lines()
            .find(|line| line.trim_start().starts_with("Running `") && line.contains(&marker))
            .unwrap_or_else(|| panic!("missing rustc line for {crate_name} in:\n{stderr}"))
    }

    #[test]
    fn cargo_1_100_native_debug_profile_keeps_dev_recipe_requirements() {
        const VERSION_PREFIX: &str = "cargo 1.100.0 (3acc79c0c ";
        if !toolchain_installed_matching("1.100.0", VERSION_PREFIX) {
            eprintln!("skipped: Cargo 1.100.0 is not installed");
            return;
        }
        let fixture = crate::cargo_layout::support::Fixture::new("profile-1-100");
        let (app, _slot_unused) = create_profile_probe_workspace(&fixture.0, "");

        // 1. Native `cargo build --profile debug` on 1.100.0 outputs to
        // `target/debug/`, yet omits debuginfo on build scripts (`build-override`).
        let native = clean_cargo_for("1.100.0", &app)
            .args(["build", "--profile", "debug", "-v"])
            .output()
            .expect("cargo 1.100.0 --profile debug");
        let native_stderr = String::from_utf8_lossy(&native.stderr);
        assert!(native.status.success(), "{native_stderr}");
        assert!(app.join("target/debug/app").is_file());
        assert!(
            !rustc_line(&native_stderr, "build_script_build").contains("debuginfo="),
            "expected native --profile debug to omit build-script debuginfo:\n{native_stderr}"
        );
        assert!(rustc_line(&native_stderr, "dep").contains("-C debuginfo=2"));
        assert!(rustc_line(&native_stderr, "app").contains("-C debuginfo=2"));

        // 2. Native `--profile debug` inherits `dev` (`CARGO_PROFILE_DEV_DEBUG`).
        std::fs::remove_dir_all(app.join("target")).expect("clean target");
        let inherited = clean_cargo_for("1.100.0", &app)
            .args(["build", "--profile", "debug", "-v"])
            .env("CARGO_PROFILE_DEV_DEBUG", "line-tables-only")
            .output()
            .expect("cargo 1.100.0 --profile debug with dev override");
        let inherited_stderr = String::from_utf8_lossy(&inherited.stderr);
        assert!(inherited.status.success(), "{inherited_stderr}");
        assert!(rustc_line(&inherited_stderr, "dep").contains("-C debuginfo=line-tables-only"));
        assert!(rustc_line(&inherited_stderr, "app").contains("-C debuginfo=line-tables-only"));

        // 3. Oxide's `dev` recipe (`Profile::Debug`) overrides `[profile.dev]`
        // settings, compiles workspace, dependency and build-script units with
        // `-C debuginfo=2`, preserves `[profile.test]` inheritance on `test`,
        // and keeps final outputs in `target/debug/` while slot intermediates
        // stay in `slot_build`.
        let (app_custom, slot_custom) = create_profile_probe_workspace(
            &fixture.0.join("custom"),
            "\n[profile.dev]\ndebug = false\n\n[profile.test]\nopt-level = 1\n",
        );
        let mut debug_build = clean_cargo_for("1.100.0", &app_custom);
        debug_build.args(["build", "-v"]);
        apply_storage(&mut debug_build, &slot_custom, &app_custom, Profile::Debug);
        let debug_out = debug_build.output().expect("oxide debug build");
        let debug_stderr = String::from_utf8_lossy(&debug_out.stderr);
        assert!(debug_out.status.success(), "{debug_stderr}");
        assert!(app_custom.join("target/debug/app").is_file());
        assert!(slot_custom.join("debug").is_dir());
        for unit in ["build_script_build", "dep", "app"] {
            assert!(
                rustc_line(&debug_stderr, unit).contains("-C debuginfo=2"),
                "expected full debuginfo for {unit}:\n{debug_stderr}"
            );
        }

        // `test` inherits `[profile.test]` (`opt-level=1`) alongside `dev` debuginfo,
        // whereas native `cargo test --profile debug` drops `[profile.test]`.
        let slot_test = fixture.0.join("slot-test/build");
        std::fs::create_dir_all(&slot_test).expect("test slot");
        let mut debug_test = clean_cargo_for("1.100.0", &app_custom);
        debug_test.args(["test", "-v"]);
        apply_storage(&mut debug_test, &slot_test, &app_custom, Profile::Debug);
        let test_out = debug_test.output().expect("oxide debug test");
        let test_stderr = String::from_utf8_lossy(&test_out.stderr);
        assert!(test_out.status.success(), "{test_stderr}");
        assert!(rustc_line(&test_stderr, "app").contains("-C opt-level=1"));
        assert!(rustc_line(&test_stderr, "app").contains("-C debuginfo=2"));
        assert!(rustc_line(&test_stderr, "build_script_build").contains("-C debuginfo=2"));

        let native_test = clean_cargo_for("1.100.0", &app_custom)
            .args(["test", "--profile", "debug", "-v"])
            .output()
            .expect("cargo test --profile debug");
        let native_test_stderr = String::from_utf8_lossy(&native_test.stderr);
        assert!(native_test.status.success(), "{native_test_stderr}");
        assert!(
            !rustc_line(&native_test_stderr, "app").contains("opt-level=1"),
            "native test --profile debug bypassed [profile.test]:\n{native_test_stderr}"
        );

        // 4. `Profile::Quick` produces `line-tables-only` for library/binary
        // units, omits build-script debuginfo, and outputs to `target/debug/`.
        std::fs::remove_dir_all(app_custom.join("target")).expect("clean target");
        let slot_quick = fixture.0.join("slot-quick/build");
        std::fs::create_dir_all(&slot_quick).expect("quick slot");
        let mut quick_build = clean_cargo_for("1.100.0", &app_custom);
        quick_build.args(["build", "-v"]);
        apply_storage(&mut quick_build, &slot_quick, &app_custom, Profile::Quick);
        let quick_out = quick_build.output().expect("oxide quick build");
        let quick_stderr = String::from_utf8_lossy(&quick_out.stderr);
        assert!(quick_out.status.success(), "{quick_stderr}");
        assert!(app_custom.join("target/debug/app").is_file());
        assert!(!rustc_line(&quick_stderr, "build_script_build").contains("debuginfo="));
        assert!(rustc_line(&quick_stderr, "dep").contains("-C debuginfo=line-tables-only"));
        assert!(rustc_line(&quick_stderr, "app").contains("-C debuginfo=line-tables-only"));
    }

    #[test]
    fn cargo_1_97_1_rejects_profile_debug_and_keeps_dev_recipe() {
        const VERSION_PREFIX: &str = "cargo 1.97.1 (c980f4866 ";
        if !toolchain_installed_matching("1.97.1", VERSION_PREFIX) {
            eprintln!("skipped: Cargo 1.97.1 is not installed");
            return;
        }
        let fixture = crate::cargo_layout::support::Fixture::new("profile-1-97-1");
        let (app, slot_build) = create_profile_probe_workspace(&fixture.0, "");

        let rejected = clean_cargo_for("1.97.1", &app)
            .args(["build", "--profile", "debug"])
            .output()
            .expect("cargo 1.97.1 --profile debug");
        assert!(!rejected.status.success());
        let rejected_stderr = String::from_utf8_lossy(&rejected.stderr);
        assert!(
            rejected_stderr.contains("profile name `debug` is reserved"),
            "{rejected_stderr}"
        );

        let mut debug_build = clean_cargo_for("1.97.1", &app);
        debug_build.args(["build", "-v"]);
        apply_storage(&mut debug_build, &slot_build, &app, Profile::Debug);
        let debug_out = debug_build.output().expect("1.97.1 oxide debug build");
        let debug_stderr = String::from_utf8_lossy(&debug_out.stderr);
        assert!(debug_out.status.success(), "{debug_stderr}");
        assert!(app.join("target/debug/app").is_file());
        for unit in ["build_script_build", "dep", "app"] {
            assert!(
                rustc_line(&debug_stderr, unit).contains("-C debuginfo=2"),
                "expected full debuginfo for {unit} on 1.97.1:\n{debug_stderr}"
            );
        }

        let slot_quick = fixture.0.join("slot-quick/build");
        std::fs::create_dir_all(&slot_quick).expect("quick slot");
        let mut quick_build = clean_cargo_for("1.97.1", &app);
        quick_build.args(["build", "-v"]);
        apply_storage(&mut quick_build, &slot_quick, &app, Profile::Quick);
        let quick_out = quick_build.output().expect("1.97.1 oxide quick build");
        let quick_stderr = String::from_utf8_lossy(&quick_out.stderr);
        assert!(quick_out.status.success(), "{quick_stderr}");
        assert!(app.join("target/debug/app").is_file());
        assert!(!rustc_line(&quick_stderr, "build_script_build").contains("debuginfo="));
        assert!(rustc_line(&quick_stderr, "dep").contains("-C debuginfo=line-tables-only"));
        assert!(rustc_line(&quick_stderr, "app").contains("-C debuginfo=line-tables-only"));
    }
}
