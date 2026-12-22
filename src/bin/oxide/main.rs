//! Unpublished `oxide` front door: Cargo with managed storage and profiles.
//!
//! Owning contract: `docs/knowledge/contracts/workflow.md`. Storage is the
//! existing lease pool; Oxide adds checkout affinity, FIFO waiting, a
//! host-wide limit and own-command crash recovery in a private control
//! directory. A checkout may take another checkout's idle compatible slot
//! only through the freshness gate. Plain `cargo` behavior is untouched.

#[cfg(not(test))]
macro_rules! print {
    ($($arg:tt)*) => {
        crate::stdout::print(format_args!($($arg)*))
    };
}

#[cfg(not(test))]
macro_rules! println {
    () => {
        crate::stdout::println(format_args!(""))
    };
    ($($arg:tt)*) => {
        crate::stdout::println(format_args!($($arg)*))
    };
}

mod adopt;
mod apple_launcher_env;
mod budget;
mod cache_wait;
mod capacity;
mod cargo_home;
mod cargo_layout;
mod cargo_lock;
mod cargo_prune;
mod child_temp;
mod clean;
mod cli;
mod config;
mod cross;
mod describe;
mod freshness;
mod graph;
mod guidance;
mod handoff;
mod identity;
mod incremental;
mod layout;
mod outputs;
mod platform;
mod pool_creation;
mod process;
mod prune;
mod removable;
mod run_snapshot;
mod runner;
mod scratch_admission;
mod scratch_io;
mod session_broker;
mod status;
mod stdout;
mod store;
mod summary;
#[cfg(test)]
#[path = "../../test_fixture.rs"]
mod test_fixture;
mod test_temp;
mod unit_records;
mod version;
mod watchdog;
mod wrapper;

use cli::Class;
#[cfg(test)]
pub(crate) use runner::leased_size;
pub(crate) use runner::{apply_storage, report_stop};
use std::ffi::{OsStr, OsString};
use std::os::unix::process::CommandExt;
use std::process::{Command, ExitCode};

/// The `cargo` rustup resolves for the current directory. Oxide never selects
/// a toolchain.
pub(crate) const CARGO: &str = "cargo";
pub(crate) const MIB: u64 = 1024 * 1024;
const USAGE: &str = "\
oxide: Cargo with managed build storage and profiles

USAGE:
    oxide <check|test|clippy|build|run> [budget options] [--profile quick|debug|release] [--no-dep-debug] [cargo args] [-- args]
    oxide <build|check|test|clippy|nextest run> [--platform <constraint>] [--run-result <path>] [cargo args]
                                         run on another platform through Barge, or record the result
    oxide build --platform <constraint> [--artifact <path>]... [cargo args]
                                         return selected binaries or named files to this workspace
    oxide build --target <triple> [--glibc <x.y>] [cargo args]
                                         cross-build; --glibc uses cargo-zigbuild with that floor
    oxide targets --json                 toolchain, installed targets and zigbuild readiness
    oxide <other cargo command> [args]   passed to Cargo; leased when it can build
    oxide exec [budget options] [--manifest-path <Cargo.toml>] [--profile quick|debug|release] [--output <member>]... -- <command> [args]
                                         run a tool that calls Cargo itself, leased
    oxide clean [--dry-run] [--include-foreign]
                                         remove <workspace>/target and slot affinity; slots stay
    oxide clean --slots [--dry-run]      retire idle slots only this checkout has used; target stays
    oxide clean <-p|--doc|--profile ...> Cargo's selected clean, same storage rules
    oxide clean --cargo-cache            one pass of Cargo's own home cleanup, no network
    oxide outputs plan|adopt|detach|cancel-reservation|status|prune
                                         permanent drive: plan, explicitly convert,
                                         detach, cancel an unused reservation,
                                         inspect or prune owned outputs; the checkout
                                         verbs accept --manifest-path <Cargo.toml>
    oxide status                         recorded pool, slots and waits; no walk or reconcile
    oxide status --json                  recorded slot inventory and recent build graphs
    oxide status --measure               bounded payload, slot, checkout and Cargo-home walks
    oxide pool register-removable <mount-point> --reserve <size> --cap <size> [--mode ...] [--payload-dir <rel>] [--outputs-dir <rel>]
                                         macOS: register an APFS volume; mode defaults to ephemeral;
                                         payload and outputs default to oxide-pool and oxide-outputs
    oxide pool set-mode <ephemeral|permanent>
                                         change mode on an existing removable registration
    oxide pool recover-interrupted <slot>
                                         release an interrupted slot once writers stopped
    oxide pool describe --json           the registered drive as read-only JSON
    oxide init [cargo init args] [path]  cargo init if no Cargo.toml, then adopt Oxide
    oxide new <path> [cargo new args]    cargo new, then adopt Oxide

Budget options (opt-in, leased commands only): --admission-budget <dur> bounds
everything before a successful primary child start (preparation, slot waits,
freshness); --execution-budget <dur> bounds compilation, Cargo locks, tests,
drain and closeout from the observed start, and a bounded `run` keeps one
cumulative window through build and program. Each is independently optional;
an omitted axis is unbounded. dur is a positive whole number of
milliseconds or seconds (30s, 1500ms); minutes and hours are refused.
An expired admission window starts no child (exit 124); an expired execution
window stops the owned group with the existing TERM/KILL escalation (exit
125). --budget-events <fd> writes one bounded JSON record per line to an
already-nonblocking writable pipe; a lost stream is reported once and a run
without a complete terminal record is unknown, never a typed success.

Profiles: quick (default, line tables) and debug (full debug info) tune Cargo's
dev profile, so outputs land in target/debug as with plain Cargo; release is the
project's own. Oxide places build output, so --target-dir and --config
build.build-dir/target-dir are refused. Adoption writes one marked block in the
Git work-tree root's AGENTS.md (the workspace's own AGENTS.md outside Git),
listing the Cargo workspaces it covers, and prints readiness; adoption does not
create an Oxide config file.
A whole-target clean refuses entries Cargo does not create in target/ unless
--include-foreign is given; --dry-run prints every path it would remove.
--platform asks Barge for a machine: an exact os-arch
(linux-x86_64, darwin-arm64), an OS, a bare architecture (any OS), any-arch,
any, host or local, with optional +need suffixes (+display, +gpu, +cores=N,
+memory=SIZE, +vram=SIZE, +label=NAME). Machines and targets are Barge's
registry and run-targets.json. A matching host runs locally. A remote
run exits with the command's code, 124 (capacity wait or preparation outlasted
the admission budget), 125 (execution budget), 130 (cancelled), 75 (the machine
failed and this host does not match) or 76 (result unconfirmed: check
`barge run status`). --run-result (or OXIDE_RUN_RESULT) writes the result JSON.
OXIDE_POOL selects the pool; OXIDE_MAX_ACTIVE sets the host-wide active-build
limit (1–32), ahead of [pool] max_active in the user config. An absent pool
named by OXIDE_POOL refuses instead of being created silently; set
OXIDE_POOL_CREATE=1 (or place the path inside OXIDE_TASK_SCRATCH_ROOT) to
create one there. The config file and the default pool still create on first
use. The automatic
macOS default is min(4, max(2, floor(physical cores/4))); other platforms and
unavailable core counts use 2.
Leased builds bypass any inherited rustc wrapper (such as sccache);
OXIDE_ALLOW_RUSTC_WRAPPER=1 keeps it, unqualified for Oxide's interruption
and toolchain identity.
OXIDE_POOL_CAP sets a new pool's soft budget (bytes, KB, MB, GB, TB, KiB, MiB,
GiB or TiB; default 100 GB); an existing pool keeps its recorded budget.
OXIDE_VERBOSE=1 includes internal pool, cache, temp and flush details in the
post-build summary; NO_COLOR, CLICOLOR_FORCE=1 and CARGO_TERM_COLOR control colour.
";

fn main() -> ExitCode {
    if let Some(code) = test_temp::hidden() {
        return ExitCode::from(code);
    }
    // The installer's effect-free capability probe, before any other work.
    if let Some(code) = handoff::hidden() {
        return ExitCode::from(code);
    }
    // The installer's effect-free build-identity probe (oxide#130).
    if let Some(code) = version::hidden() {
        return ExitCode::from(code);
    }
    // The bounded read-only capacity probe child (oxide#130), before any
    // other work: the parent runs it only for a capacity refusal.
    if let Some(code) = capacity::hidden() {
        return ExitCode::from(code);
    }
    // The detached idle-eviction trash settler (oxide#438), before any other
    // work: spawned only when pending evictions or Barge trash exist.
    if let Some(code) = runner::hidden_trash_settle() {
        return ExitCode::from(code);
    }
    if let Some(code) = prune::hidden_expiry() {
        return ExitCode::from(code);
    }
    process::started_ms();
    match std::env::var_os("OXIDE_TIMING")
        .as_deref()
        .and_then(OsStr::to_str)
    {
        Some("1") => oxide_storage::timing::start(version::source_pin()),
        Some("trace") => oxide_storage::timing::start_lock_trace(version::source_pin()),
        _ => {}
    }
    let result = run(&std::env::args_os().skip(1).collect::<Vec<_>>());
    runner::print_timing();
    if store::writer_updated() {
        let refusal = oxide_storage::lease::LeaseError::WriterUpdated;
        summary::eprint_error(&refusal.to_string());
        return ExitCode::from(refusal.exit_code());
    }
    if stdout::broken_pipe() {
        return ExitCode::SUCCESS;
    }
    match result {
        Ok(code) => ExitCode::from(code),
        Err(message) => {
            summary::eprint_error(&message);
            ExitCode::from(1)
        }
    }
}

fn run(args: &[OsString]) -> Result<u8, String> {
    let Some(first) = args.first() else {
        print!("{USAGE}");
        return Ok(0);
    };
    let command = first.to_str().ok_or("the command must be valid UTF-8")?;
    let rest = &args[1..];
    match command {
        "-h" | "--help" => {
            print!("{USAGE}");
            return Ok(0);
        }
        "-V" | "--version" => {
            // Oxide's own identity first, then Cargo's version and exit status
            // exactly as the caller's Cargo gives them. `--list` stays a
            // direct pass to Cargo with no identity lines.
            version::print_identity();
            return Err(exec_cargo(args));
        }
        "--list" => return Err(exec_cargo(args)),
        platform::BUILD_PREPARE => return platform::prepare_build(rest),
        platform::BUILD_COMMAND => return platform::execute_build(rest),
        _ if command.starts_with('+') => {
            return Err(
                "toolchain overrides are refused: Oxide uses the toolchain rustup resolves for the project"
                    .to_owned(),
            );
        }
        _ if command.starts_with('-') => {
            return Err(format!(
                "{command}: put Cargo options after the command, for example `oxide build {command}`"
            ));
        }
        _ => {}
    }
    let class = cli::classify(command);
    // `oxide <cmd> --help` / `-h` is Cargo's help, before any budget, hand-off
    // check, pool open, adoption, workspace lookup or lease (oxide#182). It
    // runs exactly `cargo <cmd> --help`. `clean`, `init` and `new` forward
    // too, so neither clean's own planning and workspace discovery nor the
    // hand-off check that reads pool control state can run for a help
    // request. The whole request is forwarded unchanged: an external
    // subcommand such as `oxide nextest run --help` takes its own arguments
    // before `--help`, and dropping them asks Cargo for a different help page
    // (or none). Help after `--` belongs to the program and keeps the owned
    // path.
    if matches!(
        class,
        Class::Modelled | Class::Building | Class::Clean | Class::Init | Class::New
    ) && cli::cargo_help(rest)
    {
        // Oxide's leading budget options are Oxide's, not Cargo's, so a help
        // request drops them. Malformed ones keep the old answer: Cargo's help.
        let mut kept = match budget::scan(rest) {
            Ok((_, kept)) => kept,
            Err(_) => rest.to_vec(),
        };
        if matches!(class, Class::Modelled | Class::Building) {
            cli::take_no_dep_debug(&mut kept);
        }
        // Oxide's platform flags are not Cargo's either, on the commands that
        // take them; any other command keeps its arguments.
        if matches!(command, "build" | "check" | "clippy" | "test" | "nextest") {
            for flag in [cli::PLATFORM, cli::RUN_RESULT] {
                let mut stripped = kept.clone();
                if cli::take_value_flag(&mut stripped, flag).is_ok() {
                    kept = stripped;
                }
            }
        }
        if command == "build" {
            let mut stripped = kept.clone();
            if cli::take_value_flags(&mut stripped, cli::ARTIFACT).is_ok() {
                kept = stripped;
            }
        }
        if class == Class::Modelled {
            let mut stripped = kept.clone();
            if cli::take_value_flag(&mut stripped, cross::GLIBC).is_ok() {
                kept = stripped;
            }
        }
        let mut forwarded = Vec::with_capacity(kept.len() + 1);
        forwarded.push(first.clone());
        forwarded.extend(kept);
        return Err(exec_cargo(&forwarded));
    }
    // The budget prefix is Oxide's on leased commands only (oxide#140). Any
    // other class refuses a reserved name by name instead of forwarding it.
    let leased = matches!(class, Class::Modelled | Class::Building | Class::Exec);
    if budget::reserved_prefix(rest) && !leased {
        return Err(
            "--admission-budget, --execution-budget and --budget-events are for leased commands (check, build, test, clippy, run, doc, bench, exec and external subcommands)"
                .to_owned(),
        );
    }
    if matches!(class, Class::Clean | Class::Init | Class::New)
        || (class == Class::Plain && !cli::is_exact_passthrough(command))
    {
        cli::refuse_unleased_platform(command, rest)?;
    }
    // One pre-effect hand-off check (oxide#122), after help, version, list and
    // toolchain handling. Leased commands do this in the runner once their
    // budgets and session membership are known.
    // `targets` reads no pool state, so it needs no hand-off.
    if !leased && !matches!(class, Class::Plain | Class::Targets) {
        if let Some(code) = handoff::preflight(false) {
            return Ok(code);
        }
    }
    match class {
        Class::Plain => Err(exec_cargo(args)),
        Class::Status => status::run(rest),
        Class::Pool => removable::run(rest),
        Class::Outputs => outputs::run(rest),
        Class::Targets => cross::run(rest),
        Class::Clean => clean::run(rest),
        Class::Init => adopt::run_init(rest),
        Class::New => adopt::run_new(rest),
        Class::Exec => {
            if let Some(invocation) = cli::parse_exec(rest)? {
                runner::run_invocation(invocation)
            } else {
                print!("{}", cli::EXEC_USAGE);
                Ok(0)
            }
        }
        Class::Modelled | Class::Building => {
            runner::run_invocation(cli::parse_leased(command, rest)?)
        }
    }
}

/// Replace Oxide with plain Cargo. Returns only on failure.
fn exec_cargo(args: &[OsString]) -> String {
    let error = Command::new(CARGO).args(args).exec();
    format!("could not start Cargo: {error}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_lists_current_outputs_pool_and_exec_options() {
        assert!(USAGE.contains("outputs plan|adopt|detach|cancel-reservation|status|prune"));
        assert!(USAGE.contains("pool recover-interrupted <slot>"));
        assert!(USAGE.contains("--output <member>"));
        assert!(!USAGE.contains("owned <checkout>/target link"));
    }
}
