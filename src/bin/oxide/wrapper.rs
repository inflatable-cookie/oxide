//! Inherited rustc wrapper policy for the Cargo calls Oxide owns (oxide#099).
//!
//! Leased builds bypass any inherited `build.rustc-wrapper` (today the
//! machine-wide sccache) by setting `RUSTC_WRAPPER` to the empty string.
//! Cargo 1.97.1 (`c980f486`) reads that variable before any config layer
//! (`GlobalContext::maybe_get_tool`, `util/context/mod.rs` 1805-1825), so it
//! beats config files, `CARGO_BUILD_RUSTC_WRAPPER` and `--config`; an empty
//! wrapper is then skipped (`ProcessBuilder::wrapped`,
//! `cargo-util/src/process_builder.rs` 549-557). Child Cargo calls, such as
//! an external subcommand's `$CARGO`, inherit the variable. The workspace
//! wrapper (`RUSTC_WORKSPACE_WRAPPER`, Clippy's driver) is a separate lookup
//! and is never touched. Only `OXIDE_ALLOW_RUSTC_WRAPPER=1` keeps the
//! inherited wrapper, which stays unqualified.

use crate::cargo_home;
use std::ffi::{OsStr, OsString};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;

/// The opt-in variable; only the exact value `1` enables it.
pub const ALLOW: &str = "OXIDE_ALLOW_RUSTC_WRAPPER";
/// Longest wrapper name or source shown in one line.
const MAX_SHOWN: usize = 160;

/// What Oxide does with an inherited rustc wrapper.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Policy {
    /// The default: Oxide's Cargo calls run without the wrapper.
    Bypass,
    /// `OXIDE_ALLOW_RUSTC_WRAPPER` is set to something other than `1`: the
    /// wrapper is still bypassed.
    BypassIgnoringOptIn,
    /// `OXIDE_ALLOW_RUSTC_WRAPPER=1`: Cargo resolves the wrapper as usual.
    Keep,
}

impl Policy {
    pub fn from_env() -> Self {
        Self::from_value(std::env::var_os(ALLOW).as_deref())
    }

    fn from_value(value: Option<&OsStr>) -> Self {
        match value {
            None => Self::Bypass,
            Some(value) if value == "1" => Self::Keep,
            Some(_) => Self::BypassIgnoringOptIn,
        }
    }

    pub fn bypasses(self) -> bool {
        self != Self::Keep
    }
}

/// Apply the policy to one Cargo call Oxide owns. Oxide's own environment
/// is never changed; plain passthrough never reaches here.
pub fn apply(command: &mut Command) {
    if Policy::from_env().bypasses() {
        command.env("RUSTC_WRAPPER", "");
    }
}

/// An isolated Kache instance for one selected pool.
///
/// The private runtime directory, config and socket are keyed by the store and
/// the effective uid, never by `TMPDIR` or the working directory: every build
/// that uses one store reaches the same daemon, so the daemon count stays
/// bounded however many scratch directories the host runs builds in. The
/// exception is a Barge run on Linux, which cannot reach another run's daemon
/// and keeps its own runtime over the same store (see [`run_runtime_dir`]).
#[derive(Clone, Debug)]
pub struct Kache {
    pub program: PathBuf,
    pub cache: PathBuf,
    runtime: PathBuf,
    daemon_tmp: PathBuf,
    config: PathBuf,
    socket: PathBuf,
    shim: PathBuf,
    max_size: Option<StoreLimit>,
}

/// Where a store limit Oxide passes to Kache comes from.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LimitSource {
    /// `[compiler_cache] max_size` in the user config.
    Config,
    /// The fixed limit of a Barge in-slot run.
    Barge,
}

/// The size limit Oxide gives Kache for one store.
///
/// It always goes into the private config as `[cache] local_max_size`. Only a
/// Barge run's fixed limit is also pinned as `KACHE_MAX_SIZE` and keyed into the
/// runtime. The user's limit is not: a variable on a daemon's command line wins
/// over the config file for that daemon's whole life, so it would stop the
/// running daemon, and any build still using the previous value, from
/// following a changed config. With the file as the one source, a change is
/// picked up by the one daemon per store (see [`Kache::prepare`]).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StoreLimit {
    bytes: u64,
    source: LimitSource,
}

const GIB: u64 = 1 << 30;
const BARGE_KACHE_MAX_BYTES: u64 = 12 * GIB;
/// What the Barge limit renders as; kept for tests that compare the text.
#[cfg(test)]
const BARGE_KACHE_MAX_SIZE: &str = "12GiB";
/// What Kache limits its store to when Oxide passes no size (`KACHE_MAX_SIZE`
/// unset): Kache's own default, not an Oxide setting.
const KACHE_DEFAULT_LIMIT: &str = "Kache's default of 5% of the volume holding the store, between 5 GiB and 100 GiB (Oxide sets no size)";

impl StoreLimit {
    /// The user's `[compiler_cache] max_size`.
    pub fn from_config(bytes: u64) -> Self {
        Self {
            bytes,
            source: LimitSource::Config,
        }
    }

    /// The fixed limit of a Barge in-slot run, whatever the user config says.
    fn barge() -> Self {
        Self {
            bytes: BARGE_KACHE_MAX_BYTES,
            source: LimitSource::Barge,
        }
    }

    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    /// The text for `KACHE_MAX_SIZE` and the runtime key, for a limit that
    /// is pinned that way.
    fn pinned_arg(&self) -> Option<String> {
        (self.source == LimitSource::Barge).then(|| self.arg())
    }

    pub fn source(&self) -> LimitSource {
        self.source
    }

    /// The one text Kache, the private config, the shim and the runtime key
    /// all see: whole GiB as `<n>GiB`, anything else as exact bytes. Both
    /// spellings are exact binary sizes Kache parses without rounding, and one
    /// size never has two spellings, so equal limits share one runtime.
    fn arg(&self) -> String {
        if self.bytes.is_multiple_of(GIB) {
            format!("{}GiB", self.bytes / GIB)
        } else {
            self.bytes.to_string()
        }
    }
}
/// Keep Unix-domain socket paths below the supported 100-byte limit.
const KACHE_SOCKET_PATH_LIMIT: usize = 100;
const SOCKET_NAME: &str = "k.sock";
/// Included in the runtime directory key so an upgrade moves off a pre-fix
/// daemon that inherited a deleted per-command temporary directory
/// (oxide#531), a per-task working directory (oxide#532) or the caller's
/// whole environment (oxide#536) without killing builds still using it. The
/// existing store is reused.
const RUNTIME_LAYOUT: &[u8] = b"runtime-v4";
/// Bound `kache daemon start` so a hung cache helper cannot block a build.
const DAEMON_START_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);
/// Poll interval while waiting for `kache daemon start` or a retry pause.
const DAEMON_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(5);
/// Brief pause between a non-zero exit and the single retry, bounded by the
/// remaining total start timeout.
const DAEMON_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(50);
/// Brief grace after a failed start exits so reader threads can drain its final
/// output lines without stalling if a grandchild kept a pipe open.
const DAEMON_OUTPUT_GRACE: std::time::Duration = std::time::Duration::from_millis(50);
/// Maximum bytes kept from the tail of each `kache daemon start` output stream.
const DAEMON_OUTPUT_TAIL_BYTES: usize = 4096;
/// Defence in depth: a shared daemon exits after this much idle time, so one
/// left behind by a host that stops building does not live forever. Kache
/// documents the setting (`[cache] daemon_idle_timeout_secs`, environment
/// equivalent `KACHE_DAEMON_IDLE_TIMEOUT`) in `docs/daemon/lifecycle.mdx`
/// under "Idle shutdown"; it is off by default. Every connection counts as
/// activity and the next cache-enabled compiler invocation restarts the
/// daemon, so a long gap between compiles costs only the restart.
const DAEMON_IDLE_TIMEOUT_SECS: u64 = 1800;
/// Test-only opt-in to keep the shared runtime directory inside assigned test
/// scratch instead of the machine-wide root.
#[cfg(debug_assertions)]
const TEST_KACHE_SCRATCH_RUNTIME: &str = "OXIDE_TEST_KACHE_SCRATCH_RUNTIME";

const MUTATORS: &[&str] = &[
    "KACHE_AUTO_CLEAN_ORPHANED_TARGETS",
    "KACHE_AUTO_SHARE_TARGET_FILES",
    "KACHE_AUTO_CLEAN_UNUSED_UNITS_DAYS",
    "KACHE_AUTO_CLEAN_OUTDATED_UNITS",
    "KACHE_AUTO_CLEAN_IDLE_TARGETS_DAYS",
    "KACHE_AUTO_RECOVER_TARGETS",
    "KACHE_SEED_NEW_TARGETS",
];

/// Caller environment the shared Kache daemon inherits, copied only when
/// present; everything else is cleared so agent and task identifiers,
/// unrelated project secrets and ambient KACHE_* options cannot reach a
/// daemon that outlives the command that started it (oxide#536). These are
/// the non-secret values Kache 2.5.0 reads for tool lookup, user and
/// version-manager detection, locale, SDK selection, Cargo/Rust paths and
/// Linux XDG config/cache locations. The daemon's `KACHE_*` values and
/// runtime-owned `TMPDIR`/`TMP`/`TEMP` are set explicitly by Oxide.
const DAEMON_ENV_ALLOWLIST: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "LC_MESSAGES",
    "SDKROOT",
    "DEVELOPER_DIR",
    "CARGO_HOME",
    "RUSTUP_HOME",
    "XDG_CONFIG_HOME",
    "XDG_CACHE_HOME",
];

/// One allowlisted caller value as the daemon should see it. The Barge in-slot
/// command overrides `CARGO_HOME` on the Cargo child (which is what the shim
/// sees), so the pre-Cargo start uses that same effective value and both daemon
/// start paths agree.
fn daemon_inherited_env(name: &str) -> Option<OsString> {
    if name == "CARGO_HOME" && crate::runner::in_barge_slot_env() {
        if let Some(home) = crate::runner::barge_cargo_home() {
            return Some(home.into_os_string());
        }
    }
    if name == "SDKROOT" && crate::apple_launcher_env::inherited_sdkroot_is_leaked() {
        return None;
    }
    std::env::var_os(name)
}

/// Select a candidate without writing anything. Status uses this too.
pub fn kache_candidate(
    mode: crate::config::CompilerCacheMode,
    max_size: Option<u64>,
    pool: &Path,
) -> Result<Kache, String> {
    if mode == crate::config::CompilerCacheMode::Off {
        return Err("disabled (config/env)".into());
    }
    if !Policy::from_env().bypasses() {
        return Err("inherited wrapper explicitly enabled".into());
    }
    if crate::runner::in_barge_slot_env() {
        return Err("disabled inside Barge slot".into());
    }
    let parent = pool.parent().ok_or("disabled (pool has no parent)")?;
    let cache = parent.join("oxide-kache-cache-v1");
    let root = kache_runtime_root()?;
    let limit = max_size.map(StoreLimit::from_config);
    let candidate = candidate_for(kache_program()?, cache, limit, &root)?;
    candidate.check_inherited()?;
    Ok(candidate)
}

/// Select an isolated Kache candidate for a Barge in-slot command.
pub fn kache_barge_candidate(mode: crate::config::CompilerCacheMode) -> Result<Kache, String> {
    if !crate::runner::in_barge_slot_env() {
        return Err("disabled outside Barge slot".into());
    }
    if mode == crate::config::CompilerCacheMode::Off {
        return Err("disabled (config/env)".into());
    }
    if !Policy::from_env().bypasses() {
        return Err("inherited wrapper explicitly enabled".into());
    }
    let shared = std::env::var_os("BARGE_SHARED_CACHE_DIR")
        .filter(|value| !value.is_empty())
        .ok_or("disabled (BARGE_SHARED_CACHE_DIR is not set)")?;
    let shared = PathBuf::from(shared);
    let metadata = std::fs::symlink_metadata(&shared)
        .map_err(|error| format!("disabled (cannot inspect BARGE_SHARED_CACHE_DIR: {error})"))?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err("disabled (BARGE_SHARED_CACHE_DIR must name an existing directory)".into());
    }
    let shared = std::fs::canonicalize(&shared)
        .map_err(|error| format!("disabled (cannot resolve BARGE_SHARED_CACHE_DIR: {error})"))?;
    let program = kache_program()?;
    let store = shared.join("kache");
    let max_size = Some(StoreLimit::barge());
    let scratch = std::env::var_os("BARGE_SCRATCH_DIR");
    let candidate = match run_runtime_dir(cfg!(target_os = "linux"), scratch.as_deref()) {
        Some(runtime) => candidate_at(program, store, max_size, runtime),
        // One runtime per store, never one per slot work directory.
        None => candidate_for(program, store, max_size, &kache_runtime_root()?)?,
    };
    candidate.check_inherited()?;
    Ok(candidate)
}

/// The runtime directory a Barge run on Linux keeps to itself (oxide#552).
///
/// Barge's `unit` isolation stops a run from connecting to a daemon started
/// outside it, so with one shared runtime every run that overlaps the daemon's
/// owner fails with `daemon endpoint permission denied`. `BARGE_SCRATCH_DIR`
/// is the key because Barge creates it fresh for each run and removes it when
/// the run ends. Keeping the runtime inside it also leaves its cleanup, even
/// after a crash, to the directory's owner: Oxide never has to judge whether
/// another run's runtime is still in use. A daemon that outlives its run
/// (`isolation: "none"`) exits once its config file has gone.
///
/// `None` selects the runtime shared by the whole store: off Linux, where Barge
/// does not isolate runs, without a usable scratch directory, or when the
/// socket path would be too long.
fn run_runtime_dir(isolates_runs: bool, scratch: Option<&OsStr>) -> Option<PathBuf> {
    let scratch = scratch.filter(|_| isolates_runs).map(Path::new)?;
    if !scratch.is_absolute() {
        return None;
    }
    let runtime = std::fs::canonicalize(scratch).ok()?.join("kache");
    (scratch.is_dir() && socket_path_fits(&runtime.join(SOCKET_NAME))).then_some(runtime)
}

fn kache_program() -> Result<PathBuf, String> {
    use std::os::unix::fs::PermissionsExt;
    check_host_config(Path::new("/etc/kache/config.toml"))?;
    let path = std::env::var_os("PATH").ok_or("not installed")?;
    let program = std::env::split_paths(&path)
        .map(|dir| dir.join("kache"))
        .find(|path| {
            std::fs::metadata(path)
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
        .ok_or("not installed")?;
    let program = std::fs::canonicalize(program)
        .map_err(|e| format!("disabled (cannot resolve kache: {e})"))?;

    Ok(program)
}

/// Environment variable naming the per-command sentinel file the Kache shim
/// creates when its compiler output carries the daemon's incomplete-response
/// message (oxide#494). Set by Oxide on the leased child only; the shim
/// creates the file, Oxide checks it after the child exits and removes it.
pub(crate) const KACHE_HINT_ENV: &str = "OXIDE_KACHE_HINT_FILE";
/// The Kache daemon failure Oxide hints on: the daemon dropped a compiler
/// execution response, so the wrapped compiler failed without compiling.
/// Matches the message the Kache client prints to the compiler's stderr.
pub(crate) const KACHE_INCOMPLETE_RESPONSE: &str = "incomplete compiler execution response";
/// What Oxide prints after the summary when a leased child exits non-zero
/// after the shim saw the incomplete-response message (oxide#494): the
/// daemon dropped a response, a retry usually passes, and
/// `OXIDE_COMPILER_CACHE=off` bypasses Kache for one run. Oxide never
/// retries automatically.
pub(crate) const KACHE_INCOMPLETE_HINT: &str = "the compiler cache daemon dropped a response (kache: incomplete compiler execution response); retrying the command usually passes, or run once with OXIDE_COMPILER_CACHE=off to bypass kache";
/// Bump when the shim script changes: the filename keys the verified private
/// file, so a new script gets a new file instead of failing closed against
/// the previous version's content (oxide#494, oxide#531, oxide#532,
/// oxide#536). Old shims are left for any running previous-version build;
/// they claim nothing new, until a changed size limit sends them to the
/// current shim ([`Kache::forward_older_shims`]).
const SHIM_VERSION: &str = "7";
/// The file in the runtime directory that says a daemon is changing over to a
/// new size limit. Its presence holds back new compiler invocations (see
/// [`Kache::shim_text`]); it is removed once the daemon has been replaced. It
/// holds the time, in seconds since the epoch, until which they wait.
const CHANGEOVER_MARKER: &str = ".oxide-changeover";
/// How long, in seconds, compiler invocations wait for the daemon to be
/// replaced. A compile that runs longer keeps the old daemon alive past the
/// wait; invocations then run their compiler directly, without the cache and
/// without touching the daemon, until it has been replaced.
const CHANGEOVER_WAIT_SECS: u64 = 600;

fn candidate_for(
    program: PathBuf,
    cache: PathBuf,
    max_size: Option<StoreLimit>,
    root: &RuntimeRoot,
) -> Result<Kache, String> {
    let runtime = root.path.join(runtime_dir_name(
        crate::process::effective_uid(),
        &cache,
        max_size
            .as_ref()
            .and_then(StoreLimit::pinned_arg)
            .as_deref(),
    ));
    let candidate = candidate_at(program, cache, max_size, runtime);
    if (!candidate.runtime.is_absolute() && !root.relative) || !socket_path_fits(&candidate.socket)
    {
        return Err("disabled (private runtime socket path is too long)".into());
    }
    Ok(candidate)
}

fn socket_path_fits(socket: &Path) -> bool {
    socket.as_os_str().len() < KACHE_SOCKET_PATH_LIMIT
}

/// Derive every private path from one runtime directory. Creates nothing.
fn candidate_at(
    program: PathBuf,
    cache: PathBuf,
    max_size: Option<StoreLimit>,
    runtime: PathBuf,
) -> Kache {
    use std::os::unix::ffi::OsStrExt;
    let daemon_tmp = runtime.join("tmp");
    let config = runtime.join("kache.toml");
    let socket = runtime.join(SOCKET_NAME);
    let shim = runtime.join(format!(
        "shim-v{SHIM_VERSION}-{}",
        short_tag(program.as_os_str().as_bytes())
    ));
    Kache {
        program,
        cache,
        runtime,
        daemon_tmp,
        config,
        socket,
        shim,
        max_size,
    }
}

/// The first 8 bytes of a SHA-256 digest as 16 lower-case hex digits.
fn short_tag(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    oxide_storage::lower_hex(&Sha256::digest(bytes)[..8])
}

/// The name of the one runtime directory a store and effective uid own.
fn runtime_dir_name(uid: u32, cache: &Path, max_size: Option<&str>) -> String {
    use std::os::unix::ffi::OsStrExt;
    // The store is the sharing key. A different size cap or runtime layout is
    // different private state, so it needs its own runtime rather than a
    // conflicting one.
    let mut identity = cache.as_os_str().as_bytes().to_vec();
    identity.push(0);
    identity.extend_from_slice(max_size.unwrap_or_default().as_bytes());
    identity.push(0);
    identity.extend_from_slice(RUNTIME_LAYOUT);
    format!("ok-{uid}-{}", short_tag(&identity))
}

/// Where one host keeps every store's runtime directory.
struct RuntimeRoot {
    path: PathBuf,
    /// Set only by the test hook, whose path is relative to a working
    /// directory it proves is inside assigned scratch.
    relative: bool,
}

/// A short, stable root outside `TMPDIR`. A leased command's temporary
/// directory changes per task and per Effigy scratch, so `TMPDIR` cannot key
/// shared state; `/private/tmp` on macOS also avoids the `/tmp` symlink.
fn kache_runtime_root() -> Result<RuntimeRoot, String> {
    #[cfg(debug_assertions)]
    if std::env::var_os(TEST_KACHE_SCRATCH_RUNTIME).as_deref() == Some(OsStr::new("1")) {
        return test_kache_runtime_root().map(|path| RuntimeRoot {
            path,
            relative: true,
        });
    }
    Ok(machine_runtime_root())
}

/// The every-day root for debug and release binaries. It selects a path and
/// creates nothing.
fn machine_runtime_root() -> RuntimeRoot {
    RuntimeRoot {
        path: PathBuf::from(if cfg!(target_os = "macos") {
            "/private/tmp"
        } else {
            "/tmp"
        }),
        relative: false,
    }
}

/// Integration tests opt into a cwd-relative directory inside assigned scratch;
/// ordinary debug and release binaries keep the machine-wide short root.
#[cfg(debug_assertions)]
fn test_kache_runtime_root() -> Result<PathBuf, String> {
    let internal_root = std::env::var_os("OXIDE_TEST_INTERNAL_ROOT");
    let task_root = std::env::var_os("OXIDE_TASK_SCRATCH_ROOT");
    let (internal_root, task_root) = match (internal_root, task_root) {
        (Some(internal_root), Some(task_root)) => {
            (PathBuf::from(internal_root), PathBuf::from(task_root))
        }
        _ => return Err("disabled (test scratch roots are incomplete)".into()),
    };
    if !internal_root.is_absolute() || !task_root.is_absolute() {
        return Err("disabled (test scratch roots must be absolute)".into());
    }
    let internal_root = std::fs::canonicalize(internal_root)
        .map_err(|_| "disabled (cannot verify test scratch root)")?;
    let task_root = std::fs::canonicalize(task_root)
        .map_err(|_| "disabled (cannot verify test scratch root)")?;
    let current_dir =
        std::env::current_dir().map_err(|_| "disabled (cannot verify test working directory)")?;
    let current_dir = std::fs::canonicalize(current_dir)
        .map_err(|_| "disabled (cannot verify test working directory)")?;
    if !task_root.starts_with(internal_root) {
        return Err("disabled (assigned test scratch is outside the internal test root)".into());
    }
    if !current_dir.starts_with(task_root) {
        return Err("disabled (test working directory is outside assigned scratch)".into());
    }
    Ok(PathBuf::new())
}

fn check_host_config(path: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Ok(_) => Err("disabled (Kache host config exists)".into()),
        Err(error) => Err(format!(
            "disabled (cannot inspect Kache host config: {error})"
        )),
    }
}

impl Kache {
    /// The limit Oxide passes, or `None` when Kache applies its own default.
    pub fn limit(&self) -> Option<&StoreLimit> {
        self.max_size.as_ref()
    }

    /// The limit to export as `KACHE_MAX_SIZE`: none for the user's, which
    /// reaches every daemon and shim through the private config alone.
    fn pinned_size(&self) -> Option<String> {
        self.max_size.as_ref().and_then(StoreLimit::pinned_arg)
    }

    /// The store's size limit and where it comes from, for `status`. Reads
    /// no store, runs no `kache` command and scans nothing.
    pub fn limit_text(&self, config: &Path) -> String {
        self.max_size.as_ref().map_or_else(
            || KACHE_DEFAULT_LIMIT.to_owned(),
            |limit| match limit.source {
                LimitSource::Config => format!(
                    "{} (from [compiler_cache] max_size in {})",
                    limit.arg(),
                    config.display()
                ),
                LimitSource::Barge => format!("{} (fixed for Barge runs)", limit.arg()),
            },
        )
    }

    fn config_text(&self) -> Result<String, String> {
        let path = |p: &Path| -> Result<String, String> {
            let s = p.to_str().ok_or("Kache paths must be UTF-8")?;
            serde_json::to_string(s).map_err(|e| e.to_string())
        };
        let max_size = self
            .max_size
            .as_ref()
            .map_or_default(|limit| format!("local_max_size = {:?}\n", limit.arg()));
        Ok(format!("[cache]\nlocal_store = {}\n{max_size}runtime_dir = {}\nlocal_only = true\nignore_env = false\ndaemon_idle_timeout_secs = {DAEMON_IDLE_TIMEOUT_SECS}\nauto_clean_orphaned_targets = false\nauto_share_target_files = false\nauto_clean_unused_units_days = 0\nauto_clean_outdated_units = false\nauto_clean_idle_targets_days = 0\nauto_recover_targets = false\nseed_new_targets = false\n", path(&self.cache)?, path(&self.runtime)?))
    }

    fn shim_text(&self) -> Result<String, String> {
        let quote = |path: &Path| -> Result<String, String> {
            let text = path.to_str().ok_or("Kache paths must be UTF-8")?;
            Ok(format!("'{}'", text.replace('\'', "'\\''")))
        };
        let mut script = format!("#!/bin/sh\nunset KACHE_HOST_CONFIG KACHE_TRUST_DOMAIN\nKACHE_CONFIG={}\nKACHE_CACHE_DIR={}\nKACHE_RUNTIME_DIR={}\nKACHE_SOCKET_PATH={}\nKACHE_LOCAL_ONLY=1\nexport KACHE_CONFIG KACHE_CACHE_DIR KACHE_RUNTIME_DIR KACHE_SOCKET_PATH KACHE_LOCAL_ONLY\n", quote(&self.config)?, quote(&self.cache)?, quote(&self.runtime)?, quote(&self.socket)?);
        for name in MUTATORS {
            let _ = writeln!(script, "{name}=0; export {name}");
        }
        if let Some(size) = self.pinned_size() {
            let _ = writeln!(script, "KACHE_MAX_SIZE={size}; export KACHE_MAX_SIZE");
        }
        // oxide#531: ensure the shared daemon is running with the
        // runtime-owned temp directory before every compiler invocation.
        // Checking only for a missing socket misses a stale socket left by a
        // crash or SIGKILL, where Kache's own auto-start would otherwise
        // inherit the compiler's temp directory and persist until idle exit.
        // Running `daemon start` inside a subshell keeps the caller's
        // TMPDIR/TMP/TEMP and KACHE_LOCAL_ONLY=1 intact for the compiler
        // invocation; a healthy daemon responds in ~7 ms.
        // oxide#532: the subshell also `cd`s to the runtime directory, so a
        // daemon (re)started here does not inherit the compiler's working
        // directory — a task checkout that may be deleted (trashed) while
        // the shared daemon lives on, or a removable volume it would pin.
        // A failed `cd` (runtime removed) still attempts the start in the
        // caller's directory, no worse than before; the compiler invocation
        // itself stays in the caller's directory either way.
        // oxide#536: `env -i` starts `daemon start` from an empty environment
        // with the same explicit allowlist and Oxide-owned values as
        // `daemon_start_command`, so the shared daemon never inherits caller
        // markers or project secrets. The conditional operands only include
        // allowlisted variables present in the caller, matching the Rust path;
        // all of this stays inside the subshell so the compiler keeps its full
        // environment.
        let program = quote(&self.program)?;
        let daemon_tmp = quote(&self.daemon_tmp)?;
        let runtime = quote(&self.runtime)?;
        let config = quote(&self.config)?;
        let cache = quote(&self.cache)?;
        let socket = quote(&self.socket)?;
        let mut daemon_env = String::from("set --");
        for name in DAEMON_ENV_ALLOWLIST {
            let _ = write!(
                daemon_env,
                "\n[ \"${{{name}+x}}\" ] && set -- \"$@\" \"{name}=${{{name}}}\""
            );
        }
        let mut daemon_args = format!(
            "TMPDIR={daemon_tmp} TMP={daemon_tmp} TEMP={daemon_tmp} KACHE_CONFIG={config} KACHE_HOST_CONFIG= KACHE_CACHE_DIR={cache} KACHE_RUNTIME_DIR={runtime} KACHE_SOCKET_PATH={socket}"
        );
        for name in MUTATORS {
            let _ = write!(daemon_args, " {name}=0");
        }
        if let Some(size) = self.pinned_size() {
            let _ = write!(daemon_args, " KACHE_MAX_SIZE={size}");
        }
        // A changed size limit is applied by Kache's own config reload, which
        // only fires once the daemon has no request running. While builds keep
        // it busy that never happens, and the old daemon keeps sweeping to the
        // old limit. So `prepare` leaves a marker when it changes the limit
        // under a running daemon, and an invocation that finds it waits, here,
        // until that daemon is gone or replaced: the compiles already running
        // finish, the daemon goes quiet and reloads, and nothing is cut short.
        // A replaced daemon (a socket newer than the marker) or a missing one
        // ends the wait at once. The loop also starts the daemon, so a stale
        // socket after a crash is replaced rather than waited on. The marker
        // holds the time the wait ends. Past it the daemon is still the old
        // one, because a compile is still running; new work must not keep it
        // busy, so the invocation runs its compiler directly, uncached and
        // without the daemon (one in eight still starts it, in case it died),
        // until the daemon has been replaced.
        let marker = quote(&self.runtime.join(CHANGEOVER_MARKER))?;
        let _ = writeln!(
            script,
            "start_daemon() {{\nmkdir -m 700 {daemon_tmp} 2>/dev/null || true\n(cd -- {runtime} 2>/dev/null; {daemon_env}\nexec env -i \"$@\" {daemon_args} {program} daemon start >/dev/null 2>&1) || true\n}}\nif [ -e {marker} ]; then\ndeadline=\nread deadline < {marker} 2>/dev/null || true\ncase \"$deadline\" in ''|*[!0-9]*) deadline=$(($(date +%s) + {CHANGEOVER_WAIT_SECS}));; esac\nheld=0\nwhile [ -e {marker} ] && [ -S {socket} ] && [ ! {socket} -nt {marker} ]; do\nif [ \"$(date +%s)\" -ge \"$deadline\" ]; then\nheld=1\nbreak\nfi\nstart_daemon\nsleep 1\ndone\nif [ \"$held\" = 1 ]; then\n[ $(($$ % 8)) -eq 0 ] && start_daemon\nexec \"$@\"\nfi\nrm -f {marker}\nfi\nstart_daemon"
        );
        // oxide#494: when Oxide names a per-command sentinel file, tap the
        // wrapped compiler's stderr through a temp file: forward it unchanged
        // so Cargo's own output and TTY detection keep working, and create
        // the sentinel when Kache reports it dropped a response. A temp-file
        // tap delays one compiler invocation's stderr until that invocation
        // exits (rustc prints diagnostics at the end anyway) instead of
        // changing what Cargo inherits. Any tap failure falls back to a
        // direct exec so the build never depends on the hint.
        let tap_template = quote(&self.runtime.join(".oxide-shim-err-XXXXXX"))?;
        let _ = writeln!(
            script,
            "if [ -n \"$OXIDE_KACHE_HINT_FILE\" ]; then\ntap=\"$(mktemp {tap_template} 2>/dev/null)\" || exec {program} \"$@\"\ntrap 'rm -f \"$tap\"' EXIT HUP INT TERM\n{program} \"$@\" 2>\"$tap\"\nstatus=$?\ncat \"$tap\" >&2\nif grep -q '{KACHE_INCOMPLETE_RESPONSE}' \"$tap\" 2>/dev/null; then\n: > \"$OXIDE_KACHE_HINT_FILE\" 2>/dev/null || true\nfi\nrm -f \"$tap\"\ntrap - EXIT HUP INT TERM\nexit $status\nelse\nexec {program} \"$@\"\nfi"
        );
        Ok(script)
    }

    /// Check existing state without creating it; missing state is prepared on a build.
    pub fn inspect(&self) -> Result<(), String> {
        use std::os::unix::fs::MetadataExt;
        for path in [&self.cache, &self.runtime, &self.daemon_tmp] {
            match std::fs::symlink_metadata(path) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Ok(m)
                    if m.is_dir()
                        && m.uid() == crate::process::effective_uid()
                        && m.mode() & 0o777 == 0o700 => {}
                Ok(_) => {
                    return Err(format!(
                        "{} must be an owner-only directory",
                        path.display()
                    ))
                }
                Err(error) => return Err(format!("cannot inspect {}: {error}", path.display())),
            }
        }
        for path in [&self.cache, &self.runtime] {
            match std::fs::symlink_metadata(path) {
                Ok(_) => verify_cache_marker(path)?,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(format!("cannot inspect Kache state: {error}")),
            }
        }
        match std::fs::symlink_metadata(&self.shim) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Ok(_) => verify_private_file(&self.shim, self.shim_text()?.as_bytes(), 0o700)?,
            Err(error) => return Err(format!("cannot inspect Kache shim: {error}")),
        }
        match std::fs::symlink_metadata(&self.config) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Ok(_) => verify_config(&self.config, self.config_text()?.as_bytes()),
            Err(error) => Err(format!("cannot inspect Kache config: {error}")),
        }
    }

    fn check_inherited(&self) -> Result<(), String> {
        let inherited: Vec<_> = std::env::vars_os()
            .filter(|(name, _)| name.to_string_lossy().starts_with("KACHE_"))
            .collect();
        if inherited.is_empty() {
            return Ok(());
        }
        let fail = || format!("disabled (inherited {})", inherited[0].0.to_string_lossy());
        if std::env::var_os("OXIDE_MANAGED_KACHE").as_deref() != Some(OsStr::new("1")) {
            return Err(fail());
        }
        let runtime = PathBuf::from(std::env::var_os("KACHE_RUNTIME_DIR").ok_or_else(fail)?);
        let mut previous = self.clone();
        previous.runtime.clone_from(&runtime);
        previous.daemon_tmp = runtime.join("tmp");
        previous.config = runtime.join("kache.toml");
        previous.socket = runtime.join(SOCKET_NAME);
        previous.shim = runtime.join(self.shim.file_name().ok_or_else(fail)?);
        let mut expected = vec![
            ("KACHE_CONFIG", previous.config.as_os_str()),
            ("KACHE_HOST_CONFIG", OsStr::new("")),
            ("KACHE_CACHE_DIR", previous.cache.as_os_str()),
            ("KACHE_RUNTIME_DIR", previous.runtime.as_os_str()),
            ("KACHE_SOCKET_PATH", previous.socket.as_os_str()),
            ("KACHE_LOCAL_ONLY", OsStr::new("1")),
        ];
        for name in MUTATORS {
            expected.push((name, OsStr::new("0")));
        }
        let size = self.pinned_size().map(OsString::from);
        if let Some(size) = &size {
            expected.push(("KACHE_MAX_SIZE", size.as_os_str()));
        }
        if inherited.len() != expected.len()
            || expected
                .iter()
                .any(|(name, value)| std::env::var_os(name).as_deref() != Some(*value))
        {
            return Err(fail());
        }
        // All expected files must already exist; inspect alone permits missing state.
        for path in [
            &previous.cache,
            &previous.runtime,
            &previous.config,
            &previous.shim,
        ] {
            if !path.exists() {
                return Err(fail());
            }
        }
        previous.inspect().map_err(|_| fail())
    }

    /// Create or verify private state before activating the wrapper.
    ///
    /// The config is the one place that differs between size limits, and the
    /// runtime does not: every build on a store shares one daemon. A config
    /// that differs from this one only in its limit is replaced atomically. The
    /// running daemon notices within 15 seconds, waits until no request is
    /// running, drains and exits (Kache's config reload), and the next shim
    /// start brings it back with the new limit. Builds that started before the
    /// change keep working on the same daemon and follow it, because their shim
    /// pins no size either. A config that differs in anything else is refused.
    pub fn prepare(&self) -> Result<(), String> {
        self.prepare_waiting(CHANGEOVER_WAIT_SECS)
    }

    /// [`Kache::prepare`], with compiler invocations waiting `wait_secs` for a
    /// changed limit to be applied.
    fn prepare_waiting(&self, wait_secs: u64) -> Result<(), String> {
        private_cache_dir(&self.cache)?;
        private_runtime_dir(&self.runtime)?;
        private_dir(&self.daemon_tmp)?;
        let replaced = write_config(&self.config, self.config_text()?.as_bytes())?;
        write_private_file(&self.shim, self.shim_text()?.as_bytes(), 0o700)?;
        if replaced && std::fs::symlink_metadata(&self.socket).is_ok() {
            // Builds of an earlier Oxide that are still running invoke their
            // own, older shim, which waits for nothing. Send it to this one
            // before the marker is made, so no invocation goes round it.
            self.forward_older_shims();
            self.mark_changeover(wait_secs);
        }
        Ok(())
    }

    /// Replace the shims of earlier versions in this runtime, for the same
    /// compiler cache program, with a script that runs the current shim. A
    /// build that started before an upgrade still names its old shim in
    /// `RUSTC_WRAPPER` and runs it for every compiler invocation, against the
    /// same daemon. Only files of this user with the shim's own mode and name
    /// are touched, and by a rename, so a running invocation is never cut off.
    fn forward_older_shims(&self) {
        use std::os::unix::fs::OpenOptionsExt;
        let Some(current) = self.shim.file_name().and_then(|name| name.to_str()) else {
            return;
        };
        let Some(tag) = current
            .strip_prefix("shim-v")
            .and_then(|rest| rest.split_once('-'))
            .map(|(_, tag)| tag)
        else {
            return;
        };
        let Some(shim) = self.shim.to_str() else {
            return;
        };
        let forward = format!("#!/bin/sh\nexec '{}' \"$@\"\n", shim.replace('\'', "'\\''"));
        let Ok(entries) = std::fs::read_dir(&self.runtime) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            let older = name.strip_prefix("shim-v").is_some_and(|rest| {
                rest.split_once('-').is_some_and(|(version, other)| {
                    other == tag
                        && !version.is_empty()
                        && version.bytes().all(|byte| byte.is_ascii_digit())
                })
            });
            if !older || name == current {
                continue;
            }
            let path = entry.path();
            match read_owned_file(&path, 0o700) {
                Ok(text) if text != forward.as_bytes() => {}
                _ => continue,
            }
            let temp = self.runtime.join(format!(".oxide-forward-{name}"));
            let _ = std::fs::remove_file(&temp);
            let written = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o700)
                .open(&temp)
                .and_then(|mut file| {
                    use std::io::Write as _;
                    file.write_all(forward.as_bytes())
                })
                .and_then(|()| std::fs::rename(&temp, &path));
            if written.is_err() {
                let _ = std::fs::remove_file(&temp);
            }
        }
    }

    /// Say that a running daemon is to be replaced because the limit changed,
    /// so compiler invocations wait for that, for `wait_secs` (see
    /// [`Kache::shim_text`]). The marker is made after the config is replaced
    /// and is newer than the running daemon's socket. A marker that cannot be
    /// made leaves the change-over to Kache's own reload, which waits for a
    /// quiet moment.
    fn mark_changeover(&self, wait_secs: u64) {
        use std::io::Write as _;
        use std::os::unix::fs::OpenOptionsExt;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_secs());
        let marker = self.runtime.join(CHANGEOVER_MARKER);
        let _ = std::fs::remove_file(&marker);
        let _ = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(marker)
            .and_then(|mut file| writeln!(file, "{}", now + wait_secs));
    }

    /// Build the `kache daemon start` command with an empty environment plus
    /// the explicit allowlist (oxide#536), a runtime-owned temporary directory
    /// so the shared daemon never inherits a per-command `TMPDIR` (oxide#531),
    /// and the runtime directory as its working directory so it never inherits
    /// the invoking command's checkout either (oxide#532): the daemon outlives
    /// the command, and a checkout can be deleted (trashed) or sit on a
    /// removable volume while the daemon lives on.
    /// `KACHE_LOCAL_ONLY` is omitted because `local_only = true` is already in
    /// `kache.toml` and passing it here triggers a remote-in-env warning. The
    /// maintenance switches are all zero on both start paths, matching the
    /// private config, so the shared daemon never mutates target directories.
    fn daemon_start_command(&self) -> Command {
        let mut command = Command::new(&self.program);
        command.env_clear();
        for name in DAEMON_ENV_ALLOWLIST {
            if let Some(value) = daemon_inherited_env(name) {
                command.env(name, value);
            }
        }
        command
            .current_dir(&self.runtime)
            .args(["daemon", "start"])
            .env("KACHE_CONFIG", &self.config)
            .env("KACHE_HOST_CONFIG", "")
            .env("KACHE_CACHE_DIR", &self.cache)
            .env("KACHE_RUNTIME_DIR", &self.runtime)
            .env("KACHE_SOCKET_PATH", &self.socket)
            .env("TMPDIR", &self.daemon_tmp)
            .env("TMP", &self.daemon_tmp)
            .env("TEMP", &self.daemon_tmp);
        for name in MUTATORS {
            command.env(name, "0");
        }
        if let Some(size) = self.pinned_size() {
            command.env("KACHE_MAX_SIZE", size);
        }
        command
    }

    /// Ensure the shared Kache daemon is running with the runtime-owned
    /// temporary directory, recreating that directory if `/tmp` cleanup removed
    /// it. Bounded so a hung helper cannot stall the build. A quick non-zero
    /// exit is retried once within the same total timeout; timeouts, signals
    /// and admission-deadline expiry are never retried.
    pub fn ensure_daemon(&self) -> Result<DaemonStart, String> {
        self.ensure_daemon_with_timeout(DAEMON_START_TIMEOUT)
    }

    fn ensure_daemon_with_timeout(
        &self,
        timeout: std::time::Duration,
    ) -> Result<DaemonStart, String> {
        private_dir(&self.daemon_tmp)?;
        let deadline = std::time::Instant::now() + timeout;
        let first_failure = match self.run_daemon_attempt(deadline, timeout) {
            AttemptOutcome::Started => return Ok(DaemonStart::default()),
            AttemptOutcome::Fatal(reason) => return Err(reason),
            AttemptOutcome::Failed { reason, summary } => (reason, summary),
        };
        let can_retry = wait_for_retry(deadline);
        if crate::process::received_signal().is_some() || crate::budget::admission_expired() {
            return Err("Kache daemon start interrupted".into());
        }
        if !can_retry {
            return Err(first_failure.0);
        }
        match self.run_daemon_attempt(deadline, timeout) {
            AttemptOutcome::Started => Ok(DaemonStart {
                retried_after: Some(first_failure.1),
            }),
            AttemptOutcome::Failed { reason, .. } | AttemptOutcome::Fatal(reason) => Err(reason),
        }
    }

    fn run_daemon_attempt(
        &self,
        deadline: std::time::Instant,
        timeout: std::time::Duration,
    ) -> AttemptOutcome {
        use std::os::unix::process::CommandExt;
        use std::process::Stdio;
        if crate::process::received_signal().is_some() || crate::budget::admission_expired() {
            return AttemptOutcome::Fatal("Kache daemon start interrupted".into());
        }
        if std::time::Instant::now() >= deadline {
            return AttemptOutcome::Fatal(format!(
                "Kache daemon did not start within {} s",
                timeout.as_secs()
            ));
        }
        let mut child = match self
            .daemon_start_command()
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .spawn()
        {
            Ok(child) => child,
            Err(error) => {
                return AttemptOutcome::Fatal(format!("cannot start Kache daemon: {error}"));
            }
        };
        let stdout = TailReader::spawn(child.stdout.take());
        let stderr = TailReader::spawn(child.stderr.take());
        loop {
            if crate::process::received_signal().is_some() || crate::budget::admission_expired() {
                crate::describe::stop_group_and_reap(&mut child);
                return AttemptOutcome::Fatal("Kache daemon start interrupted".into());
            }
            match child.try_wait() {
                Ok(Some(status)) if status.success() => return AttemptOutcome::Started,
                Ok(Some(status)) => {
                    // Stop any helper that remained in this failed attempt's
                    // own process group; an existing healthy daemon runs in a
                    // separate group.
                    stop_remaining_group(&child);
                    let grace = deadline.min(std::time::Instant::now() + DAEMON_OUTPUT_GRACE);
                    let detail = format_daemon_output(&stderr.finish(grace), &stdout.finish(grace));
                    let (reason, summary) = match detail {
                        Some(line) => (
                            format!("Kache daemon failed to start ({status}): {line}"),
                            format!("{status}: {line}"),
                        ),
                        None => (
                            format!("Kache daemon failed to start ({status})"),
                            status.to_string(),
                        ),
                    };
                    return if status.code().is_some() {
                        AttemptOutcome::Failed { reason, summary }
                    } else {
                        AttemptOutcome::Fatal(reason)
                    };
                }
                Ok(None) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(DAEMON_POLL_INTERVAL);
                }
                Ok(None) => {
                    crate::describe::stop_group_and_reap(&mut child);
                    let detail = format_daemon_output(
                        &stderr.finish(std::time::Instant::now()),
                        &stdout.finish(std::time::Instant::now()),
                    );
                    let base = format!("Kache daemon did not start within {} s", timeout.as_secs());
                    let reason = match detail {
                        Some(line) => format!("{base}: {line}"),
                        None => base,
                    };
                    return AttemptOutcome::Fatal(reason);
                }
                Err(error) => {
                    crate::describe::stop_group_and_reap(&mut child);
                    return AttemptOutcome::Fatal(format!("cannot wait for Kache daemon: {error}"));
                }
            }
        }
    }

    pub fn apply(&self, command: &mut Command) {
        // Ambient Kache options must not redirect the isolated daemon or alter its maintenance policy.
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("KACHE_") {
                command.env_remove(name);
            }
        }
        command
            .env("OXIDE_MANAGED_KACHE", "1")
            .env("RUSTC_WRAPPER", &self.shim)
            .env("KACHE_CONFIG", &self.config)
            .env("KACHE_HOST_CONFIG", "")
            .env("KACHE_CACHE_DIR", &self.cache)
            .env("KACHE_RUNTIME_DIR", &self.runtime)
            .env("KACHE_SOCKET_PATH", &self.socket)
            .env("KACHE_LOCAL_ONLY", "1");
        for name in MUTATORS {
            command.env(name, "0");
        }
        if let Some(size) = self.pinned_size() {
            command.env("KACHE_MAX_SIZE", size);
        }
    }
}

/// Outcome of a successful [`Kache::ensure_daemon`] call.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DaemonStart {
    /// Short summary of the first failed exit when the single retry succeeded.
    pub retried_after: Option<String>,
}

enum AttemptOutcome {
    Started,
    /// Normal non-zero exit that may be retried while the total deadline allows.
    Failed {
        reason: String,
        summary: String,
    },
    /// Timeout, signal, admission expiry, spawn failure or wait error: never retried.
    Fatal(String),
}

#[derive(Default)]
struct TailBuffer {
    bytes: std::collections::VecDeque<u8>,
}

impl TailBuffer {
    fn push(&mut self, chunk: &[u8]) {
        if chunk.len() >= DAEMON_OUTPUT_TAIL_BYTES {
            self.bytes.clear();
            let start = chunk.len() - DAEMON_OUTPUT_TAIL_BYTES;
            self.bytes.extend(&chunk[start..]);
            return;
        }
        let overflow = (self.bytes.len() + chunk.len()).saturating_sub(DAEMON_OUTPUT_TAIL_BYTES);
        if overflow > 0 {
            self.bytes.drain(..overflow);
        }
        self.bytes.extend(chunk);
    }

    fn snapshot(&self) -> Vec<u8> {
        self.bytes.iter().copied().collect()
    }
}

struct TailReader {
    buffer: std::sync::Arc<std::sync::Mutex<TailBuffer>>,
    done: std::sync::mpsc::Receiver<()>,
}

impl TailReader {
    fn spawn(pipe: Option<impl std::io::Read + Send + 'static>) -> Self {
        let buffer = std::sync::Arc::new(std::sync::Mutex::new(TailBuffer::default()));
        let (tx, done) = std::sync::mpsc::channel();
        if let Some(mut pipe) = pipe {
            let shared = std::sync::Arc::clone(&buffer);
            std::thread::spawn(move || {
                let mut chunk = [0_u8; 1024];
                loop {
                    match pipe.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(count) => {
                            shared
                                .lock()
                                .expect("daemon output buffer lock poisoned")
                                .push(&chunk[..count]);
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                        Err(_) => break,
                    }
                }
                let _ = tx.send(());
            });
        } else {
            let _ = tx.send(());
        }
        Self { buffer, done }
    }

    fn finish(self, grace_deadline: std::time::Instant) -> Vec<u8> {
        let remaining = grace_deadline.saturating_duration_since(std::time::Instant::now());
        let _ = self.done.recv_timeout(remaining);
        self.buffer
            .lock()
            .expect("daemon output buffer lock poisoned")
            .snapshot()
    }
}

fn format_daemon_output(stderr: &[u8], stdout: &[u8]) -> Option<String> {
    useful_line(stderr).or_else(|| useful_line(stdout))
}

fn useful_line(bytes: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(bytes);
    let line = text
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    Some(shown(line))
}

fn stop_remaining_group(child: &std::process::Child) {
    if let Ok(pid) = i32::try_from(child.id()) {
        if !crate::process::group_empty(pid) {
            crate::process::signal_group(pid, libc::SIGKILL);
        }
    }
}

fn wait_for_retry(deadline: std::time::Instant) -> bool {
    let pause = deadline.min(std::time::Instant::now() + DAEMON_RETRY_DELAY);
    while std::time::Instant::now() < pause {
        if crate::process::received_signal().is_some() || crate::budget::admission_expired() {
            return false;
        }
        let left = pause.saturating_duration_since(std::time::Instant::now());
        std::thread::sleep(left.min(DAEMON_POLL_INTERVAL));
    }
    std::time::Instant::now() < deadline
}

fn write_private_file(path: &Path, text: &[u8], mode: u32) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    if path.exists() {
        return verify_private_file(path, text, mode);
    }
    let parent = path.parent().ok_or("Kache file has no parent")?;
    let temp = parent.join(format!(
        ".oxide-{}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed),
        path.file_name()
            .ok_or("Kache file has no name")?
            .to_string_lossy()
    ));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(&temp)
        .map_err(|e| format!("cannot create {}: {e}", temp.display()))?;
    let result = (|| {
        file.write_all(text)
            .map_err(|e| format!("cannot write {}: {e}", temp.display()))?;
        // Linking publishes complete content without replacing an existing, possibly foreign file.
        match std::fs::hard_link(&temp, path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(format!("cannot publish {}: {e}", path.display())),
        }
        verify_private_file(path, text, mode)
    })();
    let _ = std::fs::remove_file(temp);
    result
}

/// The private config with its limit line removed, to compare two configs that
/// may differ only in the store's size limit.
fn without_limit(text: &[u8]) -> Vec<u8> {
    text.split_inclusive(|byte| *byte == b'\n')
        .filter(|line| !line.starts_with(b"local_max_size = "))
        .flatten()
        .copied()
        .collect()
}

/// Verify the private config, allowing the size limit to differ: `prepare`
/// replaces it, and `status` only reports.
fn verify_config(path: &Path, text: &[u8]) -> Result<(), String> {
    let existing = read_owned_file(path, 0o600)?;
    if without_limit(&existing) == without_limit(text) {
        Ok(())
    } else {
        Err(format!(
            "{} differs from Oxide's expected content",
            path.display()
        ))
    }
}

/// Write the private config. One that differs only in its size limit is
/// replaced by a rename, so a reader never sees a partial file. True when an
/// existing config was replaced.
fn write_config(path: &Path, text: &[u8]) -> Result<bool, String> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    if !path.exists() {
        return write_private_file(path, text, 0o600).map(|()| false);
    }
    let existing = read_owned_file(path, 0o600)?;
    if existing == text {
        return Ok(false);
    }
    if without_limit(&existing) != without_limit(text) {
        return Err(format!(
            "{} differs from Oxide's expected content",
            path.display()
        ));
    }
    let temp = path.with_file_name(format!(
        ".oxide-{}-{}",
        std::process::id(),
        path.file_name()
            .ok_or("Kache file has no name")?
            .to_string_lossy()
    ));
    let _ = std::fs::remove_file(&temp);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temp)
        .map_err(|e| format!("cannot create {}: {e}", temp.display()))?;
    let result = file
        .write_all(text)
        .map_err(|e| format!("cannot write {}: {e}", temp.display()))
        .and_then(|()| {
            std::fs::rename(&temp, path)
                .map_err(|e| format!("cannot replace {}: {e}", path.display()))
        });
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result.map(|()| true)
}

/// The content of a regular file this user owns with exactly `mode`.
fn read_owned_file(path: &Path, mode: u32) -> Result<Vec<u8>, String> {
    use std::os::unix::fs::MetadataExt;
    let metadata = std::fs::symlink_metadata(path)
        .map_err(|e| format!("cannot inspect {}: {e}", path.display()))?;
    if !metadata.is_file()
        || metadata.uid() != crate::process::effective_uid()
        || metadata.mode() & 0o777 != mode
    {
        return Err(format!("{} is not a private file", path.display()));
    }
    std::fs::read(path).map_err(|e| format!("cannot read {}: {e}", path.display()))
}

fn verify_private_file(path: &Path, text: &[u8], mode: u32) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;
    let metadata = std::fs::symlink_metadata(path)
        .map_err(|e| format!("cannot inspect {}: {e}", path.display()))?;
    if !metadata.is_file()
        || metadata.uid() != crate::process::effective_uid()
        || metadata.mode() & 0o777 != mode
        || metadata.len() != text.len() as u64
    {
        return Err(format!(
            "{} is not a private file with the expected size",
            path.display()
        ));
    }
    if std::fs::read(path).map_err(|e| format!("cannot read {}: {e}", path.display()))? != text {
        return Err(format!(
            "{} differs from Oxide's expected content",
            path.display()
        ));
    }
    Ok(())
}

/// Which Kache directory setup is verifying. The store holds cache data, so an
/// unmarked existing store is refused. The runtime holds only rebuildable state
/// and can lose its marker to macOS's `/tmp` cleaner while the owner-only
/// directory survives, so a verified runtime without its marker is marked again.
#[derive(Clone, Copy, Eq, PartialEq)]
enum KacheDir {
    Store,
    Runtime,
}

fn private_cache_dir(path: &Path) -> Result<(), String> {
    private_kache_dir(path, KacheDir::Store)
}

fn private_runtime_dir(path: &Path) -> Result<(), String> {
    private_kache_dir(path, KacheDir::Runtime)
}

fn private_kache_dir(path: &Path, kind: KacheDir) -> Result<(), String> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
    // A stable parent lock serializes creation and the marker, so an existing
    // unmarked directory is never claimed by a concurrent setup.
    let parent = path.parent().ok_or("Kache directory has no parent")?;
    let lock_path = parent.join(format!(
        ".{}.oxide-lock",
        path.file_name()
            .ok_or("Kache directory has no name")?
            .to_string_lossy()
    ));
    let lock = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&lock_path)
        .map_err(|e| format!("cannot open Kache setup lock: {e}"))?;
    let metadata = std::fs::symlink_metadata(&lock_path).map_err(|e| e.to_string())?;
    let opened = lock.metadata().map_err(|e| e.to_string())?;
    if !metadata.is_file()
        || metadata.uid() != crate::process::effective_uid()
        || metadata.mode() & 0o777 != 0o600
        || metadata.ino() != opened.ino()
        || metadata.dev() != opened.dev()
    {
        return Err("Kache setup lock is not a private file".into());
    }
    crate::budget::lock(&lock, "Kache setup")?;
    let mut builder = std::fs::DirBuilder::new();
    builder.mode(0o700);
    let created = match builder.create(path) {
        Ok(()) => true,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => false,
        Err(error) => return Err(format!("cannot create {}: {error}", path.display())),
    };
    private_dir(path)?;
    // Only a verified owner-only runtime may be re-marked; a present but wrong
    // marker, or a missing store marker, still refuses in `verify_cache_marker`.
    let marker = path.join(".oxide-kache-v1");
    let recover = kind == KacheDir::Runtime && marker_absent(&marker);
    if created || recover {
        write_private_file(&marker, b"oxide kache store v1\n", 0o600)?;
    }
    verify_cache_marker(path)
}

fn marker_absent(marker: &Path) -> bool {
    matches!(
        std::fs::symlink_metadata(marker),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound
    )
}

fn verify_cache_marker(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;
    let marker = path.join(".oxide-kache-v1");
    let metadata = std::fs::symlink_metadata(&marker)
        .map_err(|e| format!("cannot verify Kache store marker: {e}"))?;
    if !metadata.is_file()
        || metadata.uid() != crate::process::effective_uid()
        || metadata.mode() & 0o777 != 0o600
        || metadata.len() != 21
        || std::fs::read(&marker).map_err(|e| e.to_string())? != b"oxide kache store v1\n"
    {
        return Err("Kache store has no valid Oxide ownership marker".into());
    }
    Ok(())
}

fn private_dir(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    let mut builder = std::fs::DirBuilder::new();
    builder.mode(0o700);
    match builder.create(path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(format!("cannot create {}: {error}", path.display())),
    }
    let metadata = std::fs::symlink_metadata(path)
        .map_err(|error| format!("cannot inspect {}: {error}", path.display()))?;
    if !metadata.is_dir()
        || metadata.uid() != crate::process::effective_uid()
        || metadata.mode() & 0o777 != 0o700
    {
        return Err(format!(
            "{} must be an owner-only directory",
            path.display()
        ));
    }
    Ok(())
}

/// The rustc wrapper Cargo would use without Oxide, as far as Oxide can read
/// it. Diagnostic only: the bypass does not depend on it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Inherited {
    None,
    Named {
        program: String,
        source: String,
    },
    /// A layer Oxide cannot read may set one.
    Unknown(String),
}

/// Read the inherited wrapper in Cargo's order: `RUSTC_WRAPPER`, then the
/// command's `--config` values (the last wins), `CARGO_BUILD_RUSTC_WRAPPER`,
/// and config files from the current directory up, then the Cargo home.
/// `config_args` are Cargo's own arguments; pass none for an external
/// subcommand, whose arguments Cargo does not read.
pub fn inherited(config_args: &[OsString]) -> Inherited {
    let files = match (std::env::current_dir(), cargo_home::resolve()) {
        (Ok(cwd), Ok(home)) => config_files(&cwd, &home),
        (Err(error), _) => Err(format!("cannot read the current directory: {error}")),
        (_, Err(error)) => Err(error),
    };
    inherited_from(
        std::env::var_os("RUSTC_WRAPPER").as_deref(),
        config_values(config_args),
        std::env::var_os("CARGO_BUILD_RUSTC_WRAPPER").as_deref(),
        files,
        cargo_home::read_config,
    )
}

/// The config files Cargo 1.97.1 reads, highest precedence first
/// (`GlobalContext::walk_tree` and `get_file_path`, `util/context/mod.rs`
/// 1630-1706): in `.cargo/` of the current directory and each ancestor, then
/// in the Cargo home unless an ancestor already covered it, one file per
/// directory. `config` wins over `config.toml` when both exist, and Cargo
/// ignores the `.toml`. The clean safety gate's own helper deliberately reads
/// both; this one mirrors Cargo for an accurate name.
pub(crate) fn config_files(cwd: &Path, home: &Path) -> Result<Vec<PathBuf>, String> {
    config_directories(cwd, home)
        .iter()
        .filter_map(|dir| effective_file(dir).transpose())
        .collect()
}

pub(crate) fn config_directories(cwd: &Path, home: &Path) -> Vec<PathBuf> {
    let canonical = |dir: &Path| std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let mut directories: Vec<_> = cwd.ancestors().map(|dir| dir.join(".cargo")).collect();
    let canonical_home = canonical(home);
    if !directories
        .iter()
        .any(|dir| dir == home || canonical(dir) == canonical_home)
    {
        directories.push(home.to_path_buf());
    }
    directories
}

pub(crate) fn config_candidates(dir: &Path) -> [PathBuf; 2] {
    [dir.join("config"), dir.join("config.toml")]
}

/// Cargo's choice in one directory: `config` when it exists (a symlink is
/// followed), else an existing `config.toml`. A name Cargo would choose but
/// could not read as a regular file is an error here: the layer is unknown,
/// not absent, and a later key could hide behind it.
fn effective_file(dir: &Path) -> Result<Option<PathBuf>, String> {
    for path in config_candidates(dir) {
        match std::fs::metadata(&path) {
            Ok(metadata) if metadata.is_file() => return Ok(Some(path)),
            Ok(_) => {
                return Err(format!(
                    "Cargo config {} is not a regular file",
                    path.display()
                ))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("cannot read {}: {error}", path.display())),
        }
    }
    Ok(None)
}

fn inherited_from(
    environment: Option<&OsStr>,
    configs: Result<Vec<String>, String>,
    build_environment: Option<&OsStr>,
    files: Result<Vec<PathBuf>, String>,
    read: impl Fn(&Path) -> Result<serde_json::Value, String>,
) -> Inherited {
    if let Some(value) = environment {
        return named(value, "RUSTC_WRAPPER");
    }
    // A layer Oxide cannot read is unknown, never absent: each resolution
    // failure is only reached at its own precedence.
    let configs = match configs {
        Ok(configs) => configs,
        Err(reason) => return Inherited::Unknown(reason),
    };
    for config in configs.iter().rev() {
        match toml::from_str::<serde_json::Value>(config) {
            Ok(parsed) => match from_document(&parsed) {
                Found::Value(value) => return program(value, "--config"),
                Found::Unreadable => {
                    return Inherited::Unknown("a --config value is not a string".to_owned())
                }
                Found::Absent | Found::Included => {}
            },
            Err(_) if mentions_wrapper(config) => {
                return Inherited::Unknown("a --config value Oxide cannot parse".to_owned())
            }
            Err(_) => {}
        }
    }
    if let Some(value) = build_environment {
        return named(value, "CARGO_BUILD_RUSTC_WRAPPER");
    }
    let files = match files {
        Ok(files) => files,
        Err(reason) => return Inherited::Unknown(reason),
    };
    for file in &files {
        let source = shown(&file.display().to_string());
        let Ok(parsed) = read(file) else {
            return Inherited::Unknown(format!("{source} cannot be read"));
        };
        match from_document(&parsed) {
            Found::Value(value) => return program(value, &source),
            Found::Unreadable => {
                return Inherited::Unknown(format!("{source} sets it to a non-string"))
            }
            Found::Included => {
                return Inherited::Unknown(format!("{source} includes another config file"))
            }
            Found::Absent => {}
        }
    }
    Inherited::None
}

enum Found<'a> {
    Absent,
    Value(&'a str),
    Unreadable,
    /// `include` without the key: the included file may set it.
    Included,
}

fn from_document(document: &serde_json::Value) -> Found<'_> {
    let build = document.get("build");
    let value = build
        .and_then(|build| build.get("rustc-wrapper"))
        .or_else(|| build.and_then(|build| build.get("rustc_wrapper")));
    match value {
        Some(value) => value.as_str().map_or(Found::Unreadable, Found::Value),
        None if document.get("include").is_some() => Found::Included,
        None => Found::Absent,
    }
}

fn mentions_wrapper(config: &str) -> bool {
    config.contains("rustc-wrapper") || config.contains("rustc_wrapper")
}

fn named(value: &OsStr, source: &str) -> Inherited {
    match value.to_str() {
        Some(value) => program(value, source),
        None => Inherited::Unknown(format!("{source} is not valid UTF-8")),
    }
}

/// An empty value means no wrapper, as Cargo treats it.
fn program(value: &str, source: &str) -> Inherited {
    if value.is_empty() {
        Inherited::None
    } else {
        Inherited::Named {
            program: shown(value),
            source: source.to_owned(),
        }
    }
}

/// `--config` values before any `--`, in order. A value that is not UTF-8 is
/// reported rather than dropped: Cargo would read it, and a dropped value
/// would silently remove a layer the caller asked for.
pub(crate) fn config_values(args: &[OsString]) -> Result<Vec<String>, String> {
    let mut values = Vec::new();
    let mut iter = args.iter();
    while let Some(argument) = iter.next() {
        let encoded = argument.as_encoded_bytes();
        if let Some(value) = encoded.strip_prefix(b"--config=") {
            let value = std::str::from_utf8(value)
                .map_err(|_| "a --config value is not valid UTF-8".to_owned())?;
            values.push(value.to_owned());
            continue;
        }
        let Some(text) = argument.to_str() else {
            continue;
        };
        if text == "--" {
            break;
        }
        if text == "--config" {
            let Some(value) = iter.next() else { break };
            match value.to_str() {
                Some(value) => values.push(value.to_owned()),
                None => return Err("a --config value is not valid UTF-8".to_owned()),
            }
        }
    }
    Ok(values)
}

/// One line, bounded: control characters escaped, long text cut.
pub fn shown(text: &str) -> String {
    crate::config::escape_bounded(text, MAX_SHOWN)
}

/// The summary-line fragment for a leased command, or nothing when there is
/// nothing to report.
pub fn summary(policy: Policy, inherited: &Inherited) -> Option<String> {
    let ignored = format!("{ALLOW} is not 1, so ignored");
    match (policy, inherited) {
        (Policy::Bypass, Inherited::None) => None,
        (Policy::BypassIgnoringOptIn, Inherited::None) => Some(ignored),
        (Policy::Bypass, Inherited::Named { program, .. }) => {
            Some(format!("rustc wrapper bypassed: {program}"))
        }
        (Policy::BypassIgnoringOptIn, Inherited::Named { program, .. }) => {
            Some(format!("rustc wrapper bypassed: {program} ({ignored})"))
        }
        (Policy::Bypass, Inherited::Unknown(why)) => {
            Some(format!("any rustc wrapper bypassed (inherited one unknown: {why})"))
        }
        (Policy::BypassIgnoringOptIn, Inherited::Unknown(why)) => Some(format!(
            "any rustc wrapper bypassed (inherited one unknown: {why}; {ignored})"
        )),
        (Policy::Keep, Inherited::None) => {
            Some(format!("{ALLOW}=1 but no inherited rustc wrapper found"))
        }
        (Policy::Keep, Inherited::Named { program, .. }) => Some(format!(
            "rustc wrapper active: {program}, unqualified for Oxide's interruption and toolchain identity ({ALLOW}=1)"
        )),
        (Policy::Keep, Inherited::Unknown(why)) => Some(format!(
            "any inherited rustc wrapper active (unknown: {why}), unqualified for Oxide's interruption and toolchain identity ({ALLOW}=1)"
        )),
    }
}

/// The `status` line: the inherited wrapper and its effective state.
pub fn status_line(policy: Policy, inherited: &Inherited) -> String {
    let inherited_text = match inherited {
        Inherited::None => "none".to_owned(),
        Inherited::Named { program, source } => format!("{program} (from {source})"),
        Inherited::Unknown(why) => format!("unknown ({why})"),
    };
    let effect = match policy {
        Policy::Bypass => "bypassed for oxide builds".to_owned(),
        Policy::BypassIgnoringOptIn => {
            format!("bypassed for oxide builds; {ALLOW} is not 1, so ignored")
        }
        Policy::Keep => format!(
            "kept for oxide builds by {ALLOW}=1, unqualified for Oxide's interruption and toolchain identity"
        ),
    };
    format!("rustc wrapper: inherited {inherited_text}; {effect}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::symlink;
    use std::process::{Child, Command, ExitStatus, Stdio};
    use std::time::{Duration, Instant};

    struct Fixture(PathBuf);

    impl Fixture {
        fn new(label: &str) -> Self {
            let base = crate::test_fixture::task_scratch_dir();
            let nonce = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_nanos());
            let root = base.join(format!(
                "oxide-wrapper-{label}-{}-{nonce}",
                std::process::id()
            ));
            std::fs::create_dir(&root).expect("fixture directory");
            Self(root)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[allow(unsafe_code, reason = "Calls libc mkfifo")]
    fn create_fifo(path: &Path) {
        let name = CString::new(path.as_os_str().as_bytes()).expect("FIFO path has no NUL");
        // SAFETY: `name` is NUL-terminated and points inside the test fixture.
        let result = unsafe { libc::mkfifo(name.as_ptr(), 0o600) };
        assert_eq!(
            result,
            0,
            "cannot create FIFO: {}",
            std::io::Error::last_os_error()
        );
    }

    fn wait_child_with_timeout(child: &mut Child, timeout: Duration) -> ExitStatus {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = child.try_wait().expect("wait for FIFO test child") {
                return status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("FIFO lock test child exceeded {timeout:?}");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[allow(
        clippy::unnecessary_wraps,
        reason = "Test cases use this constructor for a present environment value"
    )]
    fn os(value: &str) -> Option<&OsStr> {
        Some(OsStr::new(value))
    }

    fn sccache(source: &str) -> Inherited {
        Inherited::Named {
            program: "/opt/homebrew/bin/sccache".to_owned(),
            source: source.to_owned(),
        }
    }

    fn reader(
        files: &'static [(&'static str, &'static str)],
    ) -> impl Fn(&Path) -> Result<serde_json::Value, String> {
        move |path| {
            let (_, text) = files
                .iter()
                .find(|(name, _)| Path::new(name) == path)
                .ok_or("missing")?;
            toml::from_str(text).map_err(|_| "unparseable".to_owned())
        }
    }

    #[test]
    fn concurrent_first_preparation_publishes_complete_private_state() {
        let root = crate::test_fixture::temp_dir()
            .join(format!("oxide-kache-race-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let candidate = Kache {
            program: root.join("kache"),
            cache: root.join("cache"),
            runtime: root.join("runtime"),
            daemon_tmp: root.join("runtime/tmp"),
            config: root.join("runtime/kache.toml"),
            socket: root.join("runtime/k.sock"),
            shim: root.join("runtime/shim-test"),
            max_size: None,
        };
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(16));
        let threads: Vec<_> = (0..16)
            .map(|_| {
                let candidate = candidate.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    candidate.prepare()
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap().unwrap();
        }
        candidate.inspect().unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn shim_reports_incomplete_daemon_responses_without_changing_output() {
        use std::os::unix::fs::PermissionsExt as _;
        let root = Fixture::new("hint");
        let runtime = root.path().join("runtime");
        std::fs::create_dir(&runtime).unwrap();
        let program = root.path().join("kache");
        let write_program = |text: &str| {
            std::fs::write(&program, text).unwrap();
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        // A fake compiler that fails the way the Kache client does when its
        // daemon drops a response.
        write_program("#!/bin/sh\necho 'stdout line'\necho 'kache: incomplete compiler execution response' >&2\nexit 3\n");
        let candidate = Kache {
            program: program.clone(),
            cache: root.path().join("cache"),
            runtime: runtime.clone(),
            daemon_tmp: runtime.join("tmp"),
            config: runtime.join("kache.toml"),
            socket: runtime.join("k.sock"),
            shim: runtime.join("shim-hint-test"),
            max_size: None,
        };
        let text = candidate.shim_text().unwrap();
        assert!(text.contains(KACHE_INCOMPLETE_RESPONSE), "{text}");
        assert!(text.contains(KACHE_HINT_ENV), "{text}");
        let shim = root.path().join("run-shim.sh");
        std::fs::write(&shim, &text).unwrap();
        std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o700)).unwrap();
        // With a sentinel path: stdout and stderr are forwarded unchanged,
        // the exit status is preserved, and the sentinel is created.
        let hint = root.path().join("hint-file");
        let out = Command::new(&shim)
            .env(KACHE_HINT_ENV, &hint)
            .output()
            .unwrap();
        assert_eq!(
            out.status.code(),
            Some(3),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(out.stdout, b"stdout line\n");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains(KACHE_INCOMPLETE_RESPONSE),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(hint.exists(), "the sentinel is created on a match");
        // A failure without the message forwards everything but creates no
        // sentinel, and a success never hints either.
        std::fs::remove_file(&hint).unwrap();
        write_program("#!/bin/sh\necho 'stdout line'\necho 'some other failure' >&2\nexit 5\n");
        let out = Command::new(&shim)
            .env(KACHE_HINT_ENV, &hint)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(5));
        assert_eq!(out.stdout, b"stdout line\n");
        assert!(String::from_utf8_lossy(&out.stderr).contains("some other failure"));
        assert!(!hint.exists(), "no sentinel without the message");
        // Without a sentinel path the shim execs the program directly.
        write_program(
            "#!/bin/sh\necho 'kache: incomplete compiler execution response' >&2\nexit 3\n",
        );
        let out = Command::new(&shim)
            .env_remove(KACHE_HINT_ENV)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(3));
        assert!(!hint.exists(), "no sentinel without a sentinel path");
    }

    #[test]
    fn runtime_state_is_shared_per_store_and_uid() {
        // The production root, so this checks the paths an ordinary binary
        // selects. `candidate_for` only derives paths: it creates nothing, which
        // keeps machine-wide state out of tests.
        let root = machine_runtime_root();
        assert!(!root.relative);
        let store = Path::new("/builds/oxide/oxide-kache-cache-v1");
        let candidate = |store: &Path, max_size| {
            candidate_for(
                PathBuf::from("/opt/kache"),
                store.to_path_buf(),
                max_size,
                &root,
            )
            .expect("candidate")
        };
        let one = candidate(store, None);
        let two = candidate(store, None);
        // Nothing about the invoking process's temporary or working directory
        // reaches the runtime: one store means one runtime, config and socket,
        // so concurrent builds reach one daemon.
        assert_eq!(one.runtime, two.runtime);
        assert_eq!(one.config, two.config);
        assert_eq!(one.socket, two.socket);
        assert_eq!(one.shim, two.shim);
        assert!(one.runtime.is_absolute());
        assert_eq!(one.runtime.parent(), Some(root.path.as_path()));
        assert!(!one.runtime.exists(), "selecting a path creates no state");
        assert!(!one.socket.exists(), "selecting a path creates no state");
        assert!(
            one.socket.as_os_str().as_bytes().len() < KACHE_SOCKET_PATH_LIMIT,
            "socket path must stay short"
        );
        // Distinct stores or caps need distinct private state.
        let other = candidate(Path::new("/builds/oxide/other-kache-cache-v1"), None);
        assert_ne!(one.runtime, other.runtime);
        assert_ne!(one.socket, other.socket);
        let barge = candidate(store, Some(StoreLimit::barge()));
        assert_ne!(one.runtime, barge.runtime);
        assert_eq!(
            one.runtime.file_name(),
            Some(OsStr::new(&runtime_dir_name(
                crate::process::effective_uid(),
                store,
                None
            )))
        );
    }

    #[test]
    fn a_barge_run_keeps_its_runtime_in_its_own_scratch_directory() {
        let root = Fixture(short_fixture("s"));
        let first = root.path().join("1");
        let second = root.path().join("2");
        for dir in [&first, &second] {
            owner_only_dir(dir, 0o700);
        }
        let pick = |scratch: &Path| run_runtime_dir(true, Some(scratch.as_os_str()));
        let runtime = pick(&first).expect("run runtime");
        assert_eq!(
            runtime.parent(),
            Some(std::fs::canonicalize(&first).expect("scratch").as_path())
        );
        assert_eq!(pick(&first), Some(runtime.clone()), "stable within a run");
        assert_ne!(pick(&second), Some(runtime.clone()), "separate across runs");
        assert!(!runtime.exists(), "selecting a path creates no state");

        // Everything else keeps the runtime shared by the store.
        assert_eq!(run_runtime_dir(false, Some(first.as_os_str())), None);
        assert_eq!(run_runtime_dir(true, None), None);
        assert_eq!(pick(Path::new("")), None);
        assert_eq!(pick(Path::new("relative")), None);
        assert_eq!(pick(&root.path().join("missing")), None);
        let file = root.path().join("file");
        std::fs::write(&file, "").expect("file");
        assert_eq!(pick(&file), None);
        let long = root.path().join("x".repeat(KACHE_SOCKET_PATH_LIMIT));
        owner_only_dir(&long, 0o700);
        assert_eq!(pick(&long), None, "the socket path must fit");
    }

    #[test]
    fn runtime_directory_names_separate_stores_and_uids() {
        let store = Path::new("/builds/oxide/oxide-kache-cache-v1");
        let name = runtime_dir_name(501, store, None);
        assert_eq!(name, format!("ok-501-{}", &name[7..]));
        assert_eq!(name.len(), 7 + 16);
        assert_eq!(name, runtime_dir_name(501, store, None));
        assert_ne!(name, runtime_dir_name(502, store, None));
        assert_ne!(
            name,
            runtime_dir_name(501, Path::new("/builds/oxide/other-kache-cache-v1"), None)
        );
        assert_ne!(
            name,
            runtime_dir_name(501, store, Some(BARGE_KACHE_MAX_SIZE))
        );
        // Must differ from the pre-runtime-v2 key so upgrading leaves any
        // running daemon with a deleted per-command TMPDIR untouched
        // (oxide#531), from the runtime-v2 key so upgrading also leaves a
        // daemon that inherited a per-task working directory untouched
        // (oxide#532), and from runtime-v3 so a daemon that inherited the
        // caller's whole environment stays untouched (oxide#536).
        let mut legacy = store.as_os_str().as_bytes().to_vec();
        legacy.push(0);
        let legacy_name = format!("ok-501-{}", short_tag(&legacy));
        assert_ne!(name, legacy_name);
        let mut v2_identity = store.as_os_str().as_bytes().to_vec();
        v2_identity.push(0);
        v2_identity.extend_from_slice(b"runtime-v2");
        assert_ne!(name, format!("ok-501-{}", short_tag(&v2_identity)));
        let mut v3_identity = store.as_os_str().as_bytes().to_vec();
        v3_identity.push(0);
        v3_identity.extend_from_slice(b"runtime-v3");
        assert_ne!(name, format!("ok-501-{}", short_tag(&v3_identity)));
    }

    #[test]
    fn daemon_start_command_uses_runtime_temp_and_clears_ambient_kache_env() {
        let root = Fixture::new("daemon-cmd");
        let candidate = kache_fixture(root.path());
        let envs: std::collections::BTreeMap<OsString, Option<OsString>> = candidate
            .daemon_start_command()
            .get_envs()
            .map(|(key, value)| (key.to_os_string(), value.map(OsStr::to_os_string)))
            .collect();
        let args: Vec<OsString> = candidate
            .daemon_start_command()
            .get_args()
            .map(OsStr::to_os_string)
            .collect();
        assert_eq!(args, [OsString::from("daemon"), OsString::from("start")]);
        // oxide#532: the shared daemon must not inherit the invoking
        // command's working directory (a checkout that may be deleted);
        // it starts in the runtime directory instead.
        assert_eq!(
            candidate.daemon_start_command().get_current_dir(),
            Some(candidate.runtime.as_path())
        );
        for name in ["TMPDIR", "TMP", "TEMP"] {
            assert_eq!(
                envs.get(OsStr::new(name)).and_then(Option::as_deref),
                Some(candidate.daemon_tmp.as_os_str()),
                "{name}"
            );
        }
        assert_eq!(
            envs.get(OsStr::new("KACHE_CONFIG"))
                .and_then(Option::as_deref),
            Some(candidate.config.as_os_str())
        );
        assert_eq!(
            envs.get(OsStr::new("KACHE_HOST_CONFIG"))
                .and_then(Option::as_deref),
            Some(OsStr::new(""))
        );
        assert_eq!(
            envs.get(OsStr::new("KACHE_CACHE_DIR"))
                .and_then(Option::as_deref),
            Some(candidate.cache.as_os_str())
        );
        assert_eq!(
            envs.get(OsStr::new("KACHE_RUNTIME_DIR"))
                .and_then(Option::as_deref),
            Some(candidate.runtime.as_os_str())
        );
        assert_eq!(
            envs.get(OsStr::new("KACHE_SOCKET_PATH"))
                .and_then(Option::as_deref),
            Some(candidate.socket.as_os_str())
        );
        assert_eq!(
            envs.get(OsStr::new("KACHE_LOCAL_ONLY"))
                .and_then(Option::as_deref),
            None,
            "daemon start must rely on local_only in kache.toml, not env"
        );

        let mut capped = candidate;
        capped.max_size = Some(StoreLimit::barge());
        let capped_envs: std::collections::BTreeMap<OsString, Option<OsString>> = capped
            .daemon_start_command()
            .get_envs()
            .map(|(key, value)| (key.to_os_string(), value.map(OsStr::to_os_string)))
            .collect();
        assert_eq!(
            capped_envs
                .get(OsStr::new("KACHE_MAX_SIZE"))
                .and_then(Option::as_deref),
            Some(OsStr::new(BARGE_KACHE_MAX_SIZE))
        );
    }

    #[test]
    fn prepare_recreates_removed_daemon_tmp_and_refuses_unsafe_entries() {
        let root = Fixture::new("daemon-tmp-recover");
        let candidate = kache_fixture(root.path());
        candidate.prepare().expect("initial prepare");
        assert!(candidate.daemon_tmp.is_dir());

        // Simulate macOS cleaning /private/tmp/ok-.../tmp.
        std::fs::remove_dir_all(&candidate.daemon_tmp).expect("remove daemon tmp");
        candidate.inspect().expect("absent daemon tmp inspects ok");
        candidate.prepare().expect("prepare recreates daemon tmp");
        assert!(candidate.daemon_tmp.is_dir());
        candidate
            .inspect()
            .expect("recreated daemon tmp inspects ok");

        // Wrong mode refuses.
        std::fs::remove_dir_all(&candidate.daemon_tmp).expect("remove daemon tmp");
        owner_only_dir(&candidate.daemon_tmp, 0o755);
        assert!(candidate
            .inspect()
            .unwrap_err()
            .contains("owner-only directory"));
        assert!(candidate
            .prepare()
            .unwrap_err()
            .contains("owner-only directory"));

        // Symlink refuses without touching target.
        std::fs::remove_dir_all(&candidate.daemon_tmp).expect("remove daemon tmp");
        let target = root.path().join("tmp-target");
        owner_only_dir(&target, 0o700);
        symlink(&target, &candidate.daemon_tmp).expect("symlink daemon tmp");
        assert!(candidate
            .inspect()
            .unwrap_err()
            .contains("owner-only directory"));
        assert!(candidate
            .prepare()
            .unwrap_err()
            .contains("owner-only directory"));
    }

    #[test]
    fn shim_restarts_missing_daemon_with_runtime_temp_and_keeps_caller_temp() {
        use std::os::unix::fs::PermissionsExt as _;
        let root = Fixture::new("shim-daemon-tmp");
        let candidate = kache_fixture(root.path());
        candidate.prepare().expect("prepare");
        let daemon_env = root.path().join("daemon.env");
        let compiler_env = root.path().join("compiler.env");
        let daemon_pwd = root.path().join("daemon.pwd");
        let compiler_pwd = root.path().join("compiler.pwd");
        let caller_tmp = root.path().join("caller-tmp");
        let caller_cwd = root.path().join("caller-cwd");
        owner_only_dir(&caller_tmp, 0o700);
        owner_only_dir(&caller_cwd, 0o700);
        std::fs::write(
            &candidate.program,
            format!(
                "#!/bin/sh\nif [ \"$1\" = daemon ] && [ \"$2\" = start ]; then\n  /usr/bin/env > '{}'\n  pwd > '{}'\n  exit 0\nfi\n/usr/bin/env > '{}'\npwd > '{}'\n",
                daemon_env.display(),
                daemon_pwd.display(),
                compiler_env.display(),
                compiler_pwd.display()
            ),
        )
        .expect("fake kache");
        std::fs::set_permissions(&candidate.program, std::fs::Permissions::from_mode(0o755))
            .expect("chmod fake kache");
        // Remove daemon_tmp to verify the shim recreates it on a mid-command
        // idle-exit restart.
        std::fs::remove_dir_all(&candidate.daemon_tmp).expect("remove daemon tmp");

        let status = Command::new(&candidate.shim)
            .arg("rustc")
            .current_dir(&caller_cwd)
            .env("TMPDIR", &caller_tmp)
            .env("TMP", &caller_tmp)
            .env("TEMP", &caller_tmp)
            .env_remove(KACHE_HINT_ENV)
            .status()
            .expect("run shim");
        assert!(status.success());
        assert!(candidate.daemon_tmp.is_dir(), "shim recreated daemon tmp");

        let read_env = |path: &Path| -> std::collections::BTreeMap<String, String> {
            std::fs::read_to_string(path)
                .expect("read recorded env")
                .lines()
                .filter_map(|line| {
                    line.split_once('=')
                        .map(|(k, v)| (k.to_owned(), v.to_owned()))
                })
                .collect()
        };
        let d_env = read_env(&daemon_env);
        let c_env = read_env(&compiler_env);
        for name in ["TMPDIR", "TMP", "TEMP"] {
            assert_eq!(
                d_env.get(name).map(String::as_str),
                candidate.daemon_tmp.to_str(),
                "daemon {name}"
            );
            assert_eq!(
                c_env.get(name).map(String::as_str),
                caller_tmp.to_str(),
                "compiler {name}"
            );
        }
        assert!(
            !d_env.contains_key("KACHE_LOCAL_ONLY"),
            "daemon start omits KACHE_LOCAL_ONLY"
        );
        assert_eq!(
            c_env.get("KACHE_LOCAL_ONLY").map(String::as_str),
            Some("1"),
            "compiler keeps KACHE_LOCAL_ONLY=1"
        );
        // oxide#532: the restart runs in the runtime directory, not the
        // caller's (which may be a checkout deleted while the daemon
        // lives on); the compiler invocation keeps the caller's cwd.
        let recorded_pwd = |path: &Path| {
            std::fs::canonicalize(
                std::fs::read_to_string(path)
                    .expect("read recorded pwd")
                    .trim(),
            )
            .expect("recorded pwd exists")
        };
        assert_eq!(
            recorded_pwd(&daemon_pwd),
            std::fs::canonicalize(&candidate.runtime).expect("runtime exists"),
            "daemon start must run in the runtime directory"
        );
        assert_eq!(
            recorded_pwd(&compiler_pwd),
            std::fs::canonicalize(&caller_cwd).expect("caller cwd exists"),
            "compiler keeps the caller's working directory"
        );
    }

    #[test]
    fn daemon_start_paths_share_minimal_environment_and_compiler_keeps_caller_env() {
        use std::os::unix::fs::PermissionsExt as _;
        let root = Fixture::new("daemon-env");
        let mut candidate = kache_fixture(root.path());
        candidate.max_size = Some(StoreLimit::barge());
        candidate.prepare().expect("prepare");
        let marker_name = "OXIDE_TEST_DAEMON_MARKER";
        let secret_name = "OXIDE_TEST_FAKE_SECRET";
        let marker = "marker-from-caller";
        let secret = "fake-project-secret";
        std::env::set_var(marker_name, marker);
        std::env::set_var(secret_name, secret);
        let daemon_a = root.path().join("daemon-a.env");
        let daemon_b = root.path().join("daemon-b.env");
        let compiler = root.path().join("compiler.env");
        let write_program = |daemon_record: &Path, compiler_record: Option<&Path>| {
            let compiler_line = compiler_record.map_or_else(String::new, |path| {
                format!("/usr/bin/env > '{}'\n", path.display())
            });
            let text = format!(
                "#!/bin/sh\nif [ \"$1\" = daemon ] && [ \"$2\" = start ]; then\n  /usr/bin/env > '{}'\n  exit 0\nfi\n{}exit 0\n",
                daemon_record.display(),
                compiler_line
            );
            std::fs::write(&candidate.program, text).expect("fake kache");
            std::fs::set_permissions(&candidate.program, std::fs::Permissions::from_mode(0o755))
                .expect("chmod fake kache");
        };

        // Path A: the pre-Cargo daemon start from Oxide's own environment.
        write_program(&daemon_a, None);
        candidate.ensure_daemon().expect("ensure_daemon succeeds");
        let env_a = recorded_env(&daemon_a);

        // Path B: the shim's per-compiler daemon start, then the compiler
        // invocation itself from the same caller environment.
        write_program(&daemon_b, Some(&compiler));
        let status = Command::new(&candidate.shim)
            .arg("rustc")
            .env_remove(KACHE_HINT_ENV)
            .status()
            .expect("run shim");
        assert!(status.success(), "shim failed: {status}");
        let env_b = recorded_env(&daemon_b);
        let compiler_env = recorded_env(&compiler);

        for (label, env) in [("path A", &env_a), ("path B", &env_b)] {
            for name in [marker_name, secret_name] {
                assert!(
                    !env.contains_key(name),
                    "{label}: daemon inherited {name}={:?}",
                    env.get(name)
                );
            }
        }
        for (name, want) in [(marker_name, marker), (secret_name, secret)] {
            assert_eq!(
                compiler_env.get(name).map(String::as_str),
                Some(want),
                "compiler invocation lost {name}"
            );
        }
        for name in ["PATH", "HOME"] {
            if let Some(value) = std::env::var_os(name) {
                assert_eq!(
                    env_a.get(name).map(String::as_str),
                    value.to_str(),
                    "path A daemon lost allowlisted {name}"
                );
            }
        }
        // The fake program's /bin/sh adds its own PWD, SHLVL and `_`; ignore
        // those shell bookkeeping entries when comparing the two starts.
        assert_eq!(
            comparable_recorded_env(&env_a),
            comparable_recorded_env(&env_b),
            "both daemon start paths must pass the same environment"
        );
        for name in ["TMPDIR", "TMP", "TEMP"] {
            assert_eq!(
                env_b.get(name).map(String::as_str),
                candidate.daemon_tmp.to_str(),
                "{name}"
            );
        }
        for name in MUTATORS {
            assert_eq!(env_a.get(*name).map(String::as_str), Some("0"), "{name}");
            assert_eq!(env_b.get(*name).map(String::as_str), Some("0"), "{name}");
        }
        for env in [&env_a, &env_b] {
            assert_eq!(env.get("KACHE_HOST_CONFIG").map(String::as_str), Some(""));
            assert!(!env.contains_key("KACHE_LOCAL_ONLY"));
            assert_eq!(
                env.get("KACHE_MAX_SIZE").map(String::as_str),
                Some(BARGE_KACHE_MAX_SIZE),
                "the shim and command paths must both pass the size cap"
            );
        }
        std::env::remove_var(marker_name);
        std::env::remove_var(secret_name);
    }

    #[test]
    fn barge_daemon_start_paths_share_the_shared_cargo_home_and_size_cap() {
        use std::os::unix::fs::PermissionsExt as _;
        const CHILD: &str = "OXIDE_TEST_DAEMON_BARGE_CHILD";
        const ROOT: &str = "OXIDE_TEST_DAEMON_BARGE_ROOT";
        if std::env::var_os(CHILD).is_some() {
            let root = PathBuf::from(std::env::var_os(ROOT).expect("child root"));
            let mut candidate = kache_fixture(&root);
            candidate.max_size = Some(StoreLimit::barge());
            candidate.prepare().expect("prepare");
            let shared = PathBuf::from(
                std::env::var_os("BARGE_SHARED_CACHE_DIR").expect("shared cache dir"),
            );
            let expected_cargo_home = shared.join("cargo");
            let daemon_a = root.join("barge-a.env");
            let daemon_b = root.join("barge-b.env");
            let write_program = |record: &Path| {
                std::fs::write(
                    &candidate.program,
                    format!(
                        "#!/bin/sh\nif [ \"$1\" = daemon ] && [ \"$2\" = start ]; then\n  /usr/bin/env > '{}'\n  exit 0\nfi\nexit 0\n",
                        record.display()
                    ),
                )
                .expect("fake kache");
                std::fs::set_permissions(
                    &candidate.program,
                    std::fs::Permissions::from_mode(0o755),
                )
                .expect("chmod fake kache");
            };
            write_program(&daemon_a);
            candidate.ensure_daemon().expect("ensure_daemon succeeds");
            let env_a = recorded_env(&daemon_a);
            write_program(&daemon_b);
            let status = Command::new(&candidate.shim)
                .arg("rustc")
                .env("CARGO_HOME", &expected_cargo_home)
                .env_remove(KACHE_HINT_ENV)
                .status()
                .expect("run shim");
            assert!(status.success(), "shim failed: {status}");
            let env_b = recorded_env(&daemon_b);
            for env in [&env_a, &env_b] {
                assert_eq!(
                    env.get("CARGO_HOME").map(String::as_str),
                    expected_cargo_home.to_str(),
                    "Barge daemon start must use the shared cargo home"
                );
                assert_eq!(
                    env.get("KACHE_MAX_SIZE").map(String::as_str),
                    Some(BARGE_KACHE_MAX_SIZE)
                );
            }
            assert_eq!(
                comparable_recorded_env(&env_a),
                comparable_recorded_env(&env_b),
                "both Barge daemon start paths must pass the same environment"
            );
            return;
        }

        let root = Fixture::new("daemon-env-barge");
        let shared = root.path().join("shared");
        let mut child = Command::new(std::env::current_exe().expect("test executable"))
            .args([
                "--exact",
                "wrapper::tests::barge_daemon_start_paths_share_the_shared_cargo_home_and_size_cap",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env(ROOT, root.path())
            .env("BARGE_WORK_DIR", root.path().join("work"))
            .env("BARGE_CACHE_DIR", root.path().join("cache"))
            .env("BARGE_SHARED_CACHE_DIR", &shared)
            .env("CARGO_HOME", root.path().join("caller-cargo-home"))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn Barge daemon-env child");
        let status = wait_child_with_timeout(&mut child, Duration::from_secs(5));
        assert!(status.success(), "Barge daemon-env child failed: {status}");
    }

    #[test]
    fn ensure_daemon_recreates_daemon_tmp_and_fails_closed_on_error() {
        use std::os::unix::fs::PermissionsExt as _;
        let root = Fixture::new("ensure-daemon");
        let candidate = kache_fixture(root.path());
        candidate.prepare().expect("prepare");
        let record = root.path().join("daemon.env");
        let record_pwd = root.path().join("daemon.pwd");
        std::fs::write(
            &candidate.program,
            format!(
                "#!/bin/sh\nif [ \"$1\" = daemon ] && [ \"$2\" = start ]; then\n  /usr/bin/env > '{}'\n  pwd > '{}'\n  exit 0\nfi\nexit 9\n",
                record.display(),
                record_pwd.display()
            ),
        )
        .expect("fake kache");
        std::fs::set_permissions(&candidate.program, std::fs::Permissions::from_mode(0o755))
            .expect("chmod fake kache");
        std::fs::remove_dir_all(&candidate.daemon_tmp).expect("remove daemon tmp");

        candidate.ensure_daemon().expect("daemon start succeeds");
        assert!(candidate.daemon_tmp.is_dir());
        let recorded = std::fs::read_to_string(&record).expect("read daemon env");
        for name in ["TMPDIR", "TMP", "TEMP"] {
            let want = format!("{name}={}", candidate.daemon_tmp.display());
            assert!(
                recorded.lines().any(|line| line == want),
                "missing {want} in {recorded}"
            );
        }
        assert!(
            !recorded
                .lines()
                .any(|line| line.starts_with("KACHE_LOCAL_ONLY=")),
            "unexpected KACHE_LOCAL_ONLY in {recorded}"
        );
        // oxide#532: `ensure_daemon` spawns the daemon in the runtime
        // directory, wherever Oxide itself was invoked from.
        let daemon_pwd = std::fs::canonicalize(
            std::fs::read_to_string(&record_pwd)
                .expect("read daemon pwd")
                .trim(),
        )
        .expect("daemon pwd exists");
        assert_eq!(
            daemon_pwd,
            std::fs::canonicalize(&candidate.runtime).expect("runtime exists"),
            "daemon start must run in the runtime directory"
        );

        std::fs::write(
            &candidate.program,
            "#!/bin/sh\necho 'socket busy' >&2\nexit 7\n",
        )
        .expect("failing fake kache");
        std::fs::set_permissions(&candidate.program, std::fs::Permissions::from_mode(0o755))
            .expect("chmod failing fake kache");
        let error = candidate
            .ensure_daemon()
            .expect_err("failing daemon start disables kache");
        assert!(error.contains("failed to start"), "{error}");
        assert!(error.contains("exit status: 7"), "{error}");
        assert!(error.contains("socket busy"), "{error}");
    }

    fn write_executable(path: &Path, script: &str) {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::write(path, script).expect("write test executable");
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
            .expect("chmod test executable");
    }

    #[test]
    fn ensure_daemon_retries_once_and_records_first_failure() {
        let root = Fixture::new("ensure-daemon-retry-ok");
        let candidate = kache_fixture(root.path());
        candidate.prepare().expect("prepare");
        let attempts = root.path().join("attempts");
        write_executable(
            &candidate.program,
            &format!(
                "#!/bin/sh\ncount=$(cat '{0}' 2>/dev/null || echo 0)\ncount=$((count + 1))\nprintf '%s' \"$count\" > '{0}'\nif [ \"$count\" -eq 1 ]; then\n  echo 'stale socket lock' >&2\n  exit 1\nfi\nexit 0\n",
                attempts.display()
            ),
        );

        let start = candidate
            .ensure_daemon()
            .expect("second daemon start succeeds");
        assert_eq!(
            start.retried_after.as_deref(),
            Some("exit status: 1: stale socket lock")
        );
        assert_eq!(
            std::fs::read_to_string(&attempts).expect("attempt count"),
            "2"
        );
    }

    #[test]
    fn ensure_daemon_fails_after_two_exits_and_prefers_stderr_over_stdout() {
        let root = Fixture::new("ensure-daemon-retry-fail");
        let candidate = kache_fixture(root.path());
        candidate.prepare().expect("prepare");
        let attempts = root.path().join("attempts");
        write_executable(
            &candidate.program,
            &format!(
                "#!/bin/sh\ncount=$(cat '{0}' 2>/dev/null || echo 0)\ncount=$((count + 1))\nprintf '%s' \"$count\" > '{0}'\necho 'stdout fallback' \necho \"stderr failure $count\" >&2\nexit 1\n",
                attempts.display()
            ),
        );

        let error = candidate
            .ensure_daemon()
            .expect_err("two failed starts disable kache");
        assert_eq!(
            std::fs::read_to_string(&attempts).expect("attempt count"),
            "2",
            "must retry exactly once"
        );
        assert!(
            error.contains("(exit status: 1): stderr failure 2"),
            "{error}"
        );
        assert!(!error.contains("stdout fallback"), "{error}");

        // When stderr is empty, the useful line comes from stdout.
        write_executable(
            &candidate.program,
            "#!/bin/sh\necho 'first stdout line'\necho 'stdout bind failed'\nexit 3\n",
        );
        let stdout_error = candidate
            .ensure_daemon()
            .expect_err("stdout-only failing start disables kache");
        assert!(
            stdout_error.contains("(exit status: 3): stdout bind failed"),
            "{stdout_error}"
        );
    }

    #[test]
    fn ensure_daemon_bounds_long_and_non_utf8_output_and_keeps_tail() {
        let root = Fixture::new("ensure-daemon-bounded-output");
        let candidate = kache_fixture(root.path());
        candidate.prepare().expect("prepare");
        let payload = root.path().join("stderr.bin");
        let mut bytes = vec![b'a'; DAEMON_OUTPUT_TAIL_BYTES * 3];
        bytes.push(b'\n');
        bytes.extend_from_slice(b"\xff\xfe\x1b[31m");
        bytes.extend_from_slice(b"final reason ");
        bytes.extend(std::iter::repeat_n(b'x', MAX_SHOWN + 50));
        bytes.extend_from_slice(b"\n   \n");
        std::fs::write(&payload, bytes).expect("stderr payload");
        write_executable(
            &candidate.program,
            &format!("#!/bin/sh\ncat '{}' >&2\nexit 1\n", payload.display()),
        );

        let error = candidate
            .ensure_daemon()
            .expect_err("failing start with noisy stderr disables kache");
        let detail = error
            .strip_prefix("Kache daemon failed to start (exit status: 1): ")
            .expect("detail suffix");
        assert!(detail.contains("final reason"), "{detail}");
        assert!(detail.contains('\u{fffd}'), "{detail}");
        assert!(detail.contains("\\u{1b}"), "{detail}");
        assert!(!detail.contains('\x1b'), "{detail}");
        assert_eq!(detail.chars().count(), MAX_SHOWN + 1, "{detail}");
        assert!(detail.ends_with('…'), "{detail}");

        // Direct unit check on a single huge line without newlines.
        let mut single = vec![b'z'; DAEMON_OUTPUT_TAIL_BYTES * 2];
        single.extend_from_slice(b"\xfftail-end");
        let formatted = format_daemon_output(&single, &[]).expect("tail line");
        assert!(formatted.ends_with("…"), "{formatted}");
        assert_eq!(formatted.chars().count(), MAX_SHOWN + 1, "{formatted}");
    }

    #[test]
    fn ensure_daemon_does_not_retry_timeout_or_signal_and_stops_helpers() {
        assert_eq!(DAEMON_START_TIMEOUT, Duration::from_secs(15));
        let root = Fixture::new("ensure-daemon-no-retry");
        let candidate = kache_fixture(root.path());
        candidate.prepare().expect("prepare");

        // Hung start: stops once at the total timeout without retrying.
        let attempts = root.path().join("hang-attempts");
        write_executable(
            &candidate.program,
            &format!(
                "#!/bin/sh\ncount=$(cat '{0}' 2>/dev/null || echo 0)\ncount=$((count + 1))\nprintf '%s' \"$count\" > '{0}'\necho 'still starting' >&2\nsleep 30\n",
                attempts.display()
            ),
        );
        let timeout = Duration::from_millis(300);
        let started = Instant::now();
        let error = candidate
            .ensure_daemon_with_timeout(timeout)
            .expect_err("hung start times out");
        let elapsed = started.elapsed();
        assert!(
            error.contains("did not start within") && error.contains("still starting"),
            "{error}"
        );
        assert_eq!(
            std::fs::read_to_string(&attempts).expect("hang attempt count"),
            "1",
            "timeout must not retry"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "hung start exceeded bound: {elapsed:?}"
        );

        // Child killed by a signal: must not retry.
        let signal_attempts = root.path().join("signal-attempts");
        write_executable(
            &candidate.program,
            &format!(
                "#!/bin/sh\ncount=$(cat '{0}' 2>/dev/null || echo 0)\ncount=$((count + 1))\nprintf '%s' \"$count\" > '{0}'\nkill -TERM $$\n",
                signal_attempts.display()
            ),
        );
        let signal_error = candidate
            .ensure_daemon_with_timeout(Duration::from_secs(2))
            .expect_err("signaled start disables kache");
        assert!(signal_error.contains("failed to start"), "{signal_error}");
        assert_eq!(
            std::fs::read_to_string(&signal_attempts).expect("signal attempt count"),
            "1",
            "signal exit must not retry"
        );

        // Failed start that leaves a helper in its own process group: helper is killed.
        let pidfile = root.path().join("helper.pid");
        write_executable(
            &candidate.program,
            &format!(
                "#!/bin/sh\nsleep 30 </dev/null >/dev/null 2>&1 &\necho $! > '{}'\necho 'bind failed' >&2\nexit 1\n",
                pidfile.display()
            ),
        );
        let helper_error = candidate
            .ensure_daemon_with_timeout(Duration::from_secs(2))
            .expect_err("failed start disables kache");
        assert!(helper_error.contains("bind failed"), "{helper_error}");
        let pid: i32 = std::fs::read_to_string(&pidfile)
            .expect("helper pid")
            .trim()
            .parse()
            .expect("numeric helper pid");
        let wait_deadline = Instant::now() + Duration::from_secs(2);
        let mut gone = false;
        while Instant::now() < wait_deadline {
            // SAFETY: signal 0 only checks whether the helper process exists.
            #[allow(unsafe_code, reason = "Checks helper process exit with signal 0")]
            let alive = unsafe { libc::kill(pid, 0) } == 0;
            if !alive {
                gone = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(gone, "helper process {pid} survived failed start");
    }

    #[test]
    fn real_kache_restores_after_first_commands_tmpdir_is_deleted() {
        use std::os::unix::fs::PermissionsExt as _;

        struct DaemonGuard {
            kache: PathBuf,
            config: PathBuf,
            cache: PathBuf,
            runtime: PathBuf,
            socket: PathBuf,
        }

        impl DaemonGuard {
            fn command(&self, args: &[&str]) -> Command {
                let mut cmd = Command::new(&self.kache);
                for (name, _) in std::env::vars_os() {
                    if name.to_string_lossy().starts_with("KACHE_") {
                        cmd.env_remove(name);
                    }
                }
                cmd.args(args)
                    .env("KACHE_CONFIG", &self.config)
                    .env("KACHE_HOST_CONFIG", "")
                    .env("KACHE_CACHE_DIR", &self.cache)
                    .env("KACHE_RUNTIME_DIR", &self.runtime)
                    .env("KACHE_SOCKET_PATH", &self.socket);
                cmd
            }
        }

        impl Drop for DaemonGuard {
            fn drop(&mut self) {
                let _ = self.command(&["daemon", "stop"]).output();
            }
        }

        let Some(real_kache) = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
            .map(|dir| dir.join("kache"))
            .find(|path| {
                std::fs::metadata(path)
                    .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            })
        else {
            eprintln!("skipping real Kache test: kache not on PATH");
            return;
        };
        let real_rustc = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
            .map(|dir| dir.join("rustc"))
            .find(|path| {
                std::fs::metadata(path)
                    .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            })
            .expect("rustc on PATH");

        // Keep the fixture directory name very short so the absolute Unix
        // domain socket path stays under KACHE_SOCKET_PATH_LIMIT inside TMPDIR.
        let nonce = std::process::id() % 997;
        let root_path = crate::test_fixture::task_scratch_dir().join(format!("k{nonce}"));
        if root_path.exists() {
            let _ = std::fs::remove_dir_all(&root_path);
        }
        std::fs::create_dir(&root_path).expect("short real-Kache fixture dir");
        let root = Fixture(root_path);
        let runtime = root.path().join("r");
        let socket = runtime.join("k.sock");
        if socket.as_os_str().as_bytes().len() >= KACHE_SOCKET_PATH_LIMIT {
            eprintln!(
                "skipping real Kache test: socket path too long ({})",
                socket.display()
            );
            return;
        }
        let candidate = Kache {
            program: real_kache.clone(),
            cache: root.path().join("c"),
            daemon_tmp: runtime.join("tmp"),
            config: runtime.join("kache.toml"),
            socket: socket.clone(),
            shim: runtime.join(format!("shim-v{SHIM_VERSION}-test")),
            runtime: runtime.clone(),
            max_size: None,
        };
        let guard = DaemonGuard {
            kache: real_kache,
            config: candidate.config.clone(),
            cache: candidate.cache.clone(),
            runtime: candidate.runtime.clone(),
            socket: candidate.socket.clone(),
        };

        let tmp1 = root.path().join("t1");
        let tmp2 = root.path().join("t2");
        let out1 = root.path().join("o1");
        let out2 = root.path().join("o2");
        let out3 = root.path().join("o3");
        // Stand-ins for the first command's checkout (ws1) and a later
        // command's checkout (ws2): the shared daemon must not inherit
        // either one's working directory (oxide#532).
        let ws1 = root.path().join("w1");
        let ws2 = root.path().join("w2");
        let rustc_env_log = root.path().join("rustc.env");
        let lib_rs = root.path().join("lib.rs");
        for dir in [&tmp1, &tmp2, &out1, &out2, &out3, &ws1, &ws2] {
            owner_only_dir(dir, 0o700);
        }
        std::fs::write(&lib_rs, "pub fn answer() -> u32 { 42 }\n").expect("lib.rs");

        // Wrap real rustc to record the TMPDIR/TMP/TEMP it receives on a miss.
        let rustc_wrapper = root.path().join("rustc");
        std::fs::write(
            &rustc_wrapper,
            format!(
                "#!/bin/sh\n/usr/bin/env > '{}'\nexec '{}' \"$@\"\n",
                rustc_env_log.display(),
                real_rustc.display()
            ),
        )
        .expect("rustc recorder");
        std::fs::set_permissions(&rustc_wrapper, std::fs::Permissions::from_mode(0o755))
            .expect("chmod rustc recorder");

        // First command prepares the runtime and compiles directly through the
        // shim with TMPDIR=tmp1 (without pre-starting the daemon), so this
        // test fails if the shim stops isolating the daemon's temp dir.
        candidate.prepare().expect("prepare");
        let compile = |tmp: &Path, out: &Path, cwd: &Path| {
            let mut cmd = Command::new(&candidate.shim);
            cmd.arg(&rustc_wrapper)
                .args(["--crate-name", "demo", "--crate-type", "lib"])
                .arg("--emit=dep-info,metadata,link")
                .arg(&lib_rs)
                .arg("--out-dir")
                .arg(out)
                .current_dir(cwd)
                .env("TMPDIR", tmp)
                .env("TMP", tmp)
                .env("TEMP", tmp)
                .env_remove(KACHE_HINT_ENV);
            let output = cmd.output().expect("compile through shim");
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        compile(&tmp1, &out1, &ws1);

        // The daemon the shim started must work in the runtime directory,
        // not in ws1 (oxide#532). `lsof` reads the live daemon's cwd; the
        // fake-Kache tests cover this assertion where `lsof` is absent.
        let daemon_pid = || {
            let state_bytes = std::fs::read(runtime.join("k.state.json")).expect("k.state.json");
            let state: serde_json::Value =
                serde_json::from_slice(&state_bytes).expect("k.state.json JSON");
            i32::try_from(state["pid"].as_u64().expect("daemon pid"))
                .expect("daemon pid fits in i32")
        };
        let assert_daemon_cwd_is_runtime = |label: &str| {
            let Some(lsof) = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
                .map(|dir| dir.join("lsof"))
                .find(|path| {
                    std::fs::metadata(path)
                        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
                })
            else {
                eprintln!("skipping daemon cwd check: lsof not on PATH");
                return;
            };
            let pid = daemon_pid();
            let out = Command::new(&lsof)
                .args(["-a", "-p", &pid.to_string(), "-d", "cwd", "-Fn"])
                .output()
                .expect("lsof daemon cwd");
            assert!(
                out.status.success(),
                "{label}: lsof failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let text = String::from_utf8_lossy(&out.stdout);
            let cwd = text
                .lines()
                .find_map(|line| line.strip_prefix("n"))
                .expect("lsof reports a cwd path");
            assert_eq!(
                std::fs::canonicalize(cwd).expect("daemon cwd exists"),
                std::fs::canonicalize(&runtime).expect("runtime exists"),
                "{label}: daemon cwd must be the runtime directory, not the first command's checkout"
            );
        };
        assert_daemon_cwd_is_runtime("after first compile from ws1");

        // The compiler child must still receive its own chosen TMPDIR (tmp1).
        let seen = std::fs::read_to_string(&rustc_env_log).expect("read rustc env");
        for name in ["TMPDIR", "TMP", "TEMP"] {
            let want = format!("{name}={}", tmp1.display());
            assert!(
                seen.lines().any(|line| line == want),
                "compiler did not keep {want}: {seen}"
            );
        }

        // Delete the first command's TMPDIR and checkout, then restore
        // into a fresh out dir from a different checkout (oxide#532).
        std::fs::remove_dir_all(&tmp1).expect("delete tmp1");
        assert!(!tmp1.exists());
        std::fs::remove_dir_all(&ws1).expect("delete ws1");
        assert!(!ws1.exists());
        compile(&tmp2, &out2, &ws2);
        assert_daemon_cwd_is_runtime("after deleting ws1");

        let check_stats = |label: &str, min_hits: u64| {
            let stats_out = guard
                .command(&["stats", "--last-build", "--json"])
                .output()
                .expect("kache stats");
            assert!(
                stats_out.status.success(),
                "{label}: {}",
                String::from_utf8_lossy(&stats_out.stderr)
            );
            let stats: serde_json::Value =
                serde_json::from_slice(&stats_out.stdout).expect("stats JSON");
            let hits = stats["report"]["summary"]["local_hits"]
                .as_u64()
                .unwrap_or(0);
            assert!(
                hits >= min_hits,
                "{label}: expected >= {min_hits} hits: {stats}"
            );
            for entry in stats["report"]["bypass"]["reasons"]
                .as_array()
                .into_iter()
                .flatten()
            {
                let reason = entry["reason"].as_str().unwrap_or("");
                assert!(
                    !reason.contains("restore failed"),
                    "{label}: unexpected restore failure: {reason}"
                );
            }
        };
        check_stats("after deleting tmp1", 1);

        // Simulate idle exit (socket unlinked) plus macOS cleaning daemon_tmp,
        // then verify the shim recreates daemon_tmp and restarts the daemon
        // cleanly without inheriting tmp2.
        let stop = guard.command(&["daemon", "stop"]).output().expect("stop");
        assert!(stop.status.success());
        assert!(!socket.exists(), "daemon stop unlinks socket");
        std::fs::remove_dir_all(&candidate.daemon_tmp).expect("remove daemon_tmp");
        compile(&tmp2, &out3, &ws2);
        assert!(candidate.daemon_tmp.is_dir(), "shim recreated daemon_tmp");
        check_stats("after idle restart and daemon_tmp cleanup", 2);

        // Simulate a daemon crash / SIGKILL leaving a stale socket behind.
        // The next compile through the shim under `tmp4` must replace the dead
        // daemon using `daemon_tmp`, not let Kache auto-start with `tmp4`.
        let tmp4 = root.path().join("t4");
        let tmp5 = root.path().join("t5");
        let out4 = root.path().join("o4");
        let out5 = root.path().join("o5");
        for dir in [&tmp4, &tmp5, &out4, &out5] {
            owner_only_dir(dir, 0o700);
        }
        let pid = daemon_pid();
        #[allow(
            unsafe_code,
            reason = "Kills test-owned Kache daemon to leave a stale socket"
        )]
        let killed = unsafe { libc::kill(pid, libc::SIGKILL) };
        assert_eq!(killed, 0, "SIGKILL test daemon {pid}");
        let wait_dead = Instant::now() + Duration::from_secs(5);
        while Instant::now() < wait_dead {
            #[allow(unsafe_code, reason = "Polls test-owned Kache daemon exit")]
            let alive = unsafe { libc::kill(pid, 0) } == 0;
            if !alive {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(socket.exists(), "SIGKILL leaves a stale socket");
        compile(&tmp4, &out4, &ws2);
        check_stats("after stale-socket restart under tmp4", 3);
        std::fs::remove_dir_all(&tmp4).expect("delete tmp4");
        compile(&tmp5, &out5, &ws2);
        check_stats("after deleting tmp4 following SIGKILL restart", 4);
    }

    #[test]
    fn real_kache_restores_a_crate_built_in_another_checkout() {
        use std::os::unix::fs::PermissionsExt as _;

        struct Stop {
            kache: PathBuf,
            config: PathBuf,
            cache: PathBuf,
            runtime: PathBuf,
            socket: PathBuf,
        }

        impl Stop {
            fn command(&self, args: &[&str]) -> Command {
                let mut cmd = Command::new(&self.kache);
                for (name, _) in std::env::vars_os() {
                    if name.to_string_lossy().starts_with("KACHE_") {
                        cmd.env_remove(name);
                    }
                }
                cmd.args(args)
                    .env("KACHE_CONFIG", &self.config)
                    .env("KACHE_HOST_CONFIG", "")
                    .env("KACHE_CACHE_DIR", &self.cache)
                    .env("KACHE_RUNTIME_DIR", &self.runtime)
                    .env("KACHE_SOCKET_PATH", &self.socket);
                cmd
            }
        }

        impl Drop for Stop {
            fn drop(&mut self) {
                let _ = self.command(&["daemon", "stop"]).output();
            }
        }

        let Some(real_kache) = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
            .map(|dir| dir.join("kache"))
            .find(|path| {
                std::fs::metadata(path)
                    .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            })
        else {
            eprintln!("skipping real Kache test: kache not on PATH");
            return;
        };
        let real_rustc = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
            .map(|dir| dir.join("rustc"))
            .find(|path| {
                std::fs::metadata(path)
                    .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            })
            .expect("rustc on PATH");
        let nonce = std::process::id() % 991;
        let root_path = crate::test_fixture::task_scratch_dir().join(format!("m{nonce}"));
        if root_path.exists() {
            let _ = std::fs::remove_dir_all(&root_path);
        }
        std::fs::create_dir(&root_path).expect("short real-Kache checkout fixture");
        let root = Fixture(root_path);
        let runtime = root.path().join("r");
        let socket = runtime.join("k.sock");
        if socket.as_os_str().as_bytes().len() >= KACHE_SOCKET_PATH_LIMIT {
            eprintln!(
                "skipping real Kache test: socket path too long ({})",
                socket.display()
            );
            return;
        }
        let candidate = Kache {
            program: real_kache.clone(),
            cache: root.path().join("c"),
            runtime: runtime.clone(),
            daemon_tmp: runtime.join("tmp"),
            config: runtime.join("kache.toml"),
            socket: socket.clone(),
            shim: runtime.join(format!("shim-v{SHIM_VERSION}-test")),
            max_size: None,
        };
        let stop = Stop {
            kache: real_kache,
            config: candidate.config.clone(),
            cache: candidate.cache.clone(),
            runtime: candidate.runtime.clone(),
            socket: candidate.socket.clone(),
        };
        let ws1 = root.path().join("a");
        let ws2 = root.path().join("b");
        let tmp = root.path().join("t");
        let out1 = root.path().join("o1");
        let out2 = root.path().join("o2");
        for dir in [&ws1, &ws2, &tmp, &out1, &out2] {
            owner_only_dir(dir, 0o700);
        }
        for ws in [&ws1, &ws2] {
            std::fs::write(ws.join("lib.rs"), "pub fn answer() -> u32 { 42 }\n")
                .expect("checkout lib.rs");
        }
        candidate.prepare().expect("prepare");
        let compile = |cwd: &Path, out: &Path| {
            let mut cmd = Command::new(&candidate.shim);
            cmd.arg(&real_rustc)
                .args(["--crate-name", "demo", "--crate-type", "lib"])
                .arg("--emit=dep-info,metadata,link")
                .arg(cwd.join("lib.rs"))
                .arg("--out-dir")
                .arg(out)
                .current_dir(cwd)
                .env("TMPDIR", &tmp)
                .env("TMP", &tmp)
                .env("TEMP", &tmp)
                .env_remove(KACHE_HINT_ENV);
            let output = cmd.output().expect("compile through shim");
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        compile(&ws1, &out1);
        compile(&ws2, &out2);
        let stats = stop
            .command(&["stats", "--last-build", "--json"])
            .output()
            .expect("kache stats");
        assert!(
            stats.status.success(),
            "{}",
            String::from_utf8_lossy(&stats.stderr)
        );
        let stats: serde_json::Value = serde_json::from_slice(&stats.stdout).expect("stats JSON");
        assert!(
            stats["report"]["summary"]["local_hits"]
                .as_u64()
                .unwrap_or(0)
                >= 1,
            "second checkout did not restore: {stats}"
        );
        for entry in stats["report"]["bypass"]["reasons"]
            .as_array()
            .into_iter()
            .flatten()
        {
            let reason = entry["reason"].as_str().unwrap_or("");
            assert!(
                !reason.contains("restore failed"),
                "unexpected restore failure: {reason}"
            );
        }
    }

    /// One isolated run's private Kache over a store it shares. Dropping it
    /// ends the run the way Barge does: the daemon stops and scratch goes.
    struct Run {
        kache: Kache,
        scratch: PathBuf,
    }

    impl Run {
        fn start(program: &Path, store: &Path, scratch: PathBuf) -> Option<Self> {
            owner_only_dir(&scratch, 0o700);
            let runtime = run_runtime_dir(true, Some(scratch.as_os_str()))?;
            Some(Self::launch(
                program,
                store,
                scratch,
                StoreLimit::barge(),
                runtime,
            ))
        }

        /// A private Kache with `limit` over `store`, its daemon running.
        fn launch(
            program: &Path,
            store: &Path,
            scratch: PathBuf,
            limit: StoreLimit,
            runtime: PathBuf,
        ) -> Self {
            let kache = candidate_at(
                program.to_path_buf(),
                store.to_path_buf(),
                Some(limit),
                runtime,
            );
            let run = Self { kache, scratch };
            run.kache.prepare().expect("prepare");
            run.kache.ensure_daemon().expect("daemon starts");
            run
        }

        /// The store limit `kache stats` reports for this run's daemon.
        fn reported_limit(&self) -> u64 {
            let mut stats = Command::new(&self.kache.program);
            self.kache.apply(&mut stats);
            let output = stats
                .args(["stats", "--json"])
                .output()
                .expect("kache stats");
            let stats: serde_json::Value =
                serde_json::from_slice(&output.stdout).expect("stats JSON");
            stats["disk"]["store_limit_bytes"]
                .as_u64()
                .expect("store limit in stats")
        }

        fn daemon_pid(&self) -> i32 {
            self.daemon_pid_now().expect("a daemon state file")
        }

        /// The recorded daemon pid, none while a daemon is being replaced.
        fn daemon_pid_now(&self) -> Option<i32> {
            let state = std::fs::read(self.kache.runtime.join("k.state.json")).ok()?;
            let state: serde_json::Value = serde_json::from_slice(&state).ok()?;
            i32::try_from(state["pid"].as_u64()?).ok()
        }

        fn signal_daemon(&self, signal: i32) -> bool {
            #[allow(unsafe_code, reason = "Signals a test-owned Kache daemon")]
            let sent = unsafe { libc::kill(self.daemon_pid(), signal) };
            sent == 0
        }

        fn crash_daemon(&self) {
            let pid = self.daemon_pid();
            assert!(self.signal_daemon(libc::SIGKILL), "kill daemon {pid}");
            let deadline = Instant::now() + Duration::from_secs(5);
            while self.signal_daemon(0) {
                assert!(Instant::now() < deadline, "daemon {pid} survived SIGKILL");
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        /// Compile `source` through the shim and return the library's bytes.
        fn compile(&self, rustc: &Path, source: &Path, label: &str) -> Vec<u8> {
            self.compile_via(&self.kache.shim, rustc, source, label)
        }

        /// [`Run::compile`] through another shim.
        fn compile_via(&self, shim: &Path, rustc: &Path, source: &Path, label: &str) -> Vec<u8> {
            let out = self.scratch.join(label);
            owner_only_dir(&out, 0o700);
            let output = Command::new(shim)
                .arg(rustc)
                .args(["--crate-name", "demo", "--crate-type", "lib"])
                .arg("--emit=dep-info,metadata,link")
                .arg(source)
                .arg("--out-dir")
                .arg(&out)
                .current_dir(&self.scratch)
                .env("TMPDIR", &self.scratch)
                .env_remove(KACHE_HINT_ENV)
                .output()
                .expect("compile through shim");
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            std::fs::read(out.join("libdemo.rlib")).expect("compiled library")
        }

        fn local_hits(&self) -> u64 {
            let mut stats = Command::new(&self.kache.program);
            self.kache.apply(&mut stats);
            let output = stats
                .args(["stats", "--last-build", "--json"])
                .output()
                .expect("kache stats");
            let stats: serde_json::Value =
                serde_json::from_slice(&output.stdout).expect("stats JSON");
            stats["report"]["summary"]["local_hits"]
                .as_u64()
                .unwrap_or(0)
        }
    }

    impl Drop for Run {
        fn drop(&mut self) {
            let mut stop = Command::new(&self.kache.program);
            self.kache.apply(&mut stop);
            let _ = stop.args(["daemon", "stop"]).output();
            let _ = std::fs::remove_dir_all(&self.scratch);
        }
    }

    #[test]
    fn real_kache_overlapping_runs_share_a_store_but_not_a_daemon() {
        let Some(program) = executable_on_path("kache") else {
            eprintln!("skipping real Kache test: kache not on PATH");
            return;
        };
        let rustc = executable_on_path("rustc").expect("rustc on PATH");
        let root = Fixture(short_fixture("o"));
        let store = root.path().join("c");
        let source = |name: &str, answer: u32| {
            let path = root.path().join(name);
            std::fs::write(&path, format!("pub fn answer() -> u32 {{ {answer} }}\n"))
                .expect("source");
            path
        };
        let one = source("one.rs", 1);
        let two = source("two.rs", 2);
        let start = |name: &str| Run::start(&program, &store, root.path().join(name));

        // A crashed run leaves a dead daemon's socket and locks behind.
        let Some(crashed) = start("0") else {
            eprintln!("skipping real Kache test: socket path too long");
            return;
        };
        crashed.crash_daemon();
        assert!(crashed.kache.socket.exists(), "a crash leaves the socket");

        let first = start("1").expect("first run");
        let second = start("2").expect("second run");
        assert_ne!(first.daemon_pid(), second.daemon_pid());

        // Both use the cache: what one run stores, the other restores.
        let built = first.compile(&rustc, &one, "a");
        assert_eq!(second.compile(&rustc, &one, "a"), built);
        assert_eq!(second.local_hits(), 1, "second run restored from the store");
        let other = second.compile(&rustc, &two, "b");
        assert_ne!(other, built);
        assert_eq!(first.compile(&rustc, &two, "b"), other);
        assert_eq!(first.local_hits(), 1, "first run restored from the store");

        // Ending one run leaves the other's daemon and files alone.
        let survivor = second.daemon_pid();
        let ended = first.scratch.clone();
        drop(first);
        assert!(!ended.exists());
        assert!(second.signal_daemon(0), "the other run's daemon is alive");
        assert_eq!(second.compile(&rustc, &one, "c"), built);
        assert_eq!(second.daemon_pid(), survivor, "and was not restarted");

        // Nor did either run touch the crashed run's leftovers. That run can
        // still recover its own runtime.
        assert!(crashed.kache.socket.exists());
        assert!(!crashed.signal_daemon(0));
        assert_eq!(crashed.compile(&rustc, &one, "a"), built);
        assert!(crashed.signal_daemon(0), "its daemon restarted");
    }

    #[test]
    fn a_configured_limit_never_changes_the_runtime_but_a_barge_limit_does() {
        let root = machine_runtime_root();
        let store = Path::new("/builds/oxide/oxide-kache-cache-v1");
        let runtime = |limit: Option<StoreLimit>| {
            candidate_for(
                PathBuf::from("/opt/kache"),
                store.to_path_buf(),
                limit,
                &root,
            )
            .expect("candidate")
            .runtime
        };
        let unset = runtime(None);
        // Every size shares the runtime the store always had: one daemon per
        // store, whatever the limit, so a change is made on that daemon.
        assert_eq!(runtime(Some(StoreLimit::from_config(300 * GIB))), unset);
        assert_eq!(runtime(Some(StoreLimit::from_config(200 * GIB))), unset);
        assert_ne!(runtime(Some(StoreLimit::barge())), unset);
    }

    #[test]
    fn a_limit_renders_as_one_exact_text() {
        for (bytes, text) in [
            (5 * GIB, "5GiB"),
            (300 * GIB, "300GiB"),
            (16 << 40, "16384GiB"),
            (300_000_000_000, "300000000000"),
            (5 * GIB + 1, "5368709121"),
        ] {
            assert_eq!(StoreLimit::from_config(bytes).arg(), text);
        }
        assert_eq!(StoreLimit::barge().arg(), BARGE_KACHE_MAX_SIZE);
    }

    #[test]
    fn a_configured_limit_lives_in_the_config_alone_and_a_barge_limit_is_pinned_too() {
        let root = Fixture::new("limit-paths");
        let env_of = |command: &Command| {
            command
                .get_envs()
                .find(|(name, _)| *name == OsStr::new("KACHE_MAX_SIZE"))
                .and_then(|(_, value)| value.map(OsStr::to_os_string))
        };
        let mut configured = kache_fixture(root.path());
        configured.max_size = Some(StoreLimit::from_config(300 * GIB));
        configured.prepare().expect("prepare");
        let config = std::fs::read_to_string(&configured.config).expect("config");
        assert!(config.contains("local_max_size = \"300GiB\"\n"), "{config}");
        // Nothing pins the size, so a daemon or build that started under an
        // earlier value follows the file when it changes.
        let shim = std::fs::read_to_string(&configured.shim).expect("shim");
        assert!(!shim.contains("KACHE_MAX_SIZE"), "{shim}");
        assert_eq!(env_of(&configured.daemon_start_command()), None);
        let mut child = Command::new("true");
        configured.apply(&mut child);
        assert_eq!(env_of(&child), None);

        // The shim is the same with and without a configured limit.
        let unset = kache_fixture(root.path());
        assert_eq!(unset.shim_text(), configured.shim_text());
        assert!(!unset
            .config_text()
            .expect("text")
            .contains("local_max_size"));

        // A Barge limit is fixed for the run's life, so it is pinned.
        let mut barge = kache_fixture(root.path());
        barge.max_size = Some(StoreLimit::barge());
        assert!(barge
            .shim_text()
            .expect("shim")
            .contains("KACHE_MAX_SIZE=12GiB; export KACHE_MAX_SIZE"));
        assert_eq!(env_of(&barge.daemon_start_command()), Some("12GiB".into()));
        let mut child = Command::new("true");
        barge.apply(&mut child);
        assert_eq!(env_of(&child), Some("12GiB".into()));

        // `status` says where each limit comes from.
        let file = Path::new("/cfg/config.toml");
        assert_eq!(
            configured.limit_text(file),
            "300GiB (from [compiler_cache] max_size in /cfg/config.toml)"
        );
        assert!(unset.limit_text(file).starts_with("Kache's default of 5%"));
        assert_eq!(barge.limit_text(file), "12GiB (fixed for Barge runs)");
    }

    #[test]
    fn a_config_that_differs_only_in_its_limit_is_replaced_and_anything_else_is_refused() {
        use std::os::unix::fs::PermissionsExt as _;
        let root = Fixture::new("limit-replace");
        let mut candidate = kache_fixture(root.path());
        candidate.prepare().expect("prepare without a limit");
        let read = |kache: &Kache| std::fs::read_to_string(&kache.config).expect("config");
        assert!(!read(&candidate).contains("local_max_size"));

        for bytes in [300 * GIB, 200 * GIB, 7 * GIB + 5] {
            candidate.max_size = Some(StoreLimit::from_config(bytes));
            candidate.inspect().expect("status accepts a limit change");
            candidate.prepare().expect("the limit is replaced");
            assert!(
                read(&candidate).contains(&format!(
                    "local_max_size = \"{}\"\n",
                    StoreLimit::from_config(bytes).arg()
                )),
                "{}",
                read(&candidate)
            );
            let mode = std::fs::metadata(&candidate.config)
                .expect("metadata")
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        // And back to none.
        candidate.max_size = None;
        candidate.prepare().expect("the limit is removed");
        assert!(!read(&candidate).contains("local_max_size"));
        // No temporary file is left beside the config.
        let leftovers: Vec<_> = std::fs::read_dir(&candidate.runtime)
            .expect("runtime")
            .flatten()
            .filter(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                name.starts_with(".oxide-") && name.ends_with("kache.toml")
            })
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");

        // A difference in anything else is still refused, with the file kept.
        candidate.max_size = Some(StoreLimit::from_config(300 * GIB));
        candidate.prepare().expect("limit");
        let mut tampered = read(&candidate);
        tampered.push_str("remote = \"elsewhere\"\n");
        std::fs::write(&candidate.config, &tampered).expect("tamper");
        std::fs::set_permissions(&candidate.config, std::fs::Permissions::from_mode(0o600))
            .expect("mode");
        candidate.max_size = Some(StoreLimit::from_config(200 * GIB));
        assert!(candidate.prepare().is_err());
        assert!(candidate.inspect().is_err());
        assert_eq!(read(&candidate), tampered);
    }

    #[test]
    fn a_changed_limit_marks_the_change_over_only_under_a_running_daemon() {
        use std::os::unix::fs::PermissionsExt as _;
        let root = Fixture::new("changeover-marker");
        let mut candidate = kache_fixture(root.path());
        let marker = candidate.runtime.join(CHANGEOVER_MARKER);
        candidate.max_size = Some(StoreLimit::from_config(100 * GIB));
        candidate.prepare().expect("first setup");
        assert!(!marker.exists(), "a first setup has nothing to change over");
        candidate.prepare().expect("same limit");
        assert!(!marker.exists(), "an unchanged limit changes nothing over");

        // A limit that changes with no daemon needs no waiting either.
        candidate.max_size = Some(StoreLimit::from_config(200 * GIB));
        candidate.prepare().expect("changed, no daemon");
        assert!(!marker.exists());

        // With a daemon's socket there, the marker follows the new config
        // and is newer than the socket.
        std::fs::write(&candidate.socket, b"").expect("socket stand-in");
        std::thread::sleep(Duration::from_millis(20));
        candidate.max_size = Some(StoreLimit::from_config(300 * GIB));
        candidate.prepare().expect("changed, daemon running");
        assert!(marker.exists());
        let modified = |path: &Path| std::fs::metadata(path).unwrap().modified().unwrap();
        assert!(modified(&marker) > modified(&candidate.socket));
        assert_eq!(
            std::fs::metadata(&marker).unwrap().permissions().mode() & 0o777,
            0o600
        );

        // Removing the setting changes the file too.
        std::fs::remove_file(&marker).unwrap();
        candidate.max_size = None;
        candidate.prepare().expect("setting removed");
        assert!(marker.exists());
    }

    #[test]
    fn a_changed_limit_sends_the_shims_of_earlier_versions_to_the_current_one() {
        use std::os::unix::fs::PermissionsExt as _;
        let root = Fixture::new("forward-shims");
        let mut candidate = kache_fixture(root.path());
        candidate.shim = candidate.runtime.join("shim-v7-abc");
        candidate.max_size = Some(StoreLimit::from_config(100 * GIB));
        candidate.prepare().expect("first setup");
        let put = |name: &str, text: &str, mode: u32| {
            let path = candidate.runtime.join(name);
            std::fs::write(&path, text).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            path
        };
        let older = put("shim-v6-abc", "#!/bin/sh\nold\n", 0o700);
        let oldest = put("shim-v2-abc", "#!/bin/sh\noldest\n", 0o700);
        let other_program = put("shim-v6-xyz", "#!/bin/sh\nother\n", 0o700);
        let loose = put("shim-v5-abc", "#!/bin/sh\nloose\n", 0o755);
        let current = std::fs::read(&candidate.shim).unwrap();
        let read = |path: &Path| std::fs::read_to_string(path).unwrap();

        // Nothing changes while the limit does not, or with no daemon.
        candidate.prepare().expect("same limit");
        candidate.max_size = Some(StoreLimit::from_config(200 * GIB));
        candidate.prepare().expect("changed, no daemon");
        assert_eq!(read(&older), "#!/bin/sh\nold\n");

        // A changed limit under a running daemon: earlier shims of this
        // program run the current one, by rename and with their own mode;
        // anything else is left alone.
        std::fs::write(&candidate.socket, b"").unwrap();
        candidate.max_size = Some(StoreLimit::from_config(300 * GIB));
        candidate.prepare().expect("changed, daemon running");
        let forward = format!("#!/bin/sh\nexec '{}' \"$@\"\n", candidate.shim.display());
        assert_eq!(read(&older), forward);
        assert_eq!(read(&oldest), forward);
        assert_eq!(
            std::fs::metadata(&older).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(read(&other_program), "#!/bin/sh\nother\n");
        assert_eq!(read(&loose), "#!/bin/sh\nloose\n");
        assert_eq!(std::fs::read(&candidate.shim).unwrap(), current);
        let leftovers: Vec<_> = std::fs::read_dir(&candidate.runtime)
            .unwrap()
            .flatten()
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".oxide-forward")
            })
            .collect();
        assert!(leftovers.is_empty());

        // Again: already forwarded, and the marker holds a future time.
        candidate.max_size = Some(StoreLimit::from_config(400 * GIB));
        candidate.prepare().expect("changed again");
        assert_eq!(read(&older), forward);
        let until: u64 = read(&candidate.runtime.join(CHANGEOVER_MARKER))
            .trim()
            .parse()
            .expect("the marker holds the time the wait ends");
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        assert!(until > now + CHANGEOVER_WAIT_SECS - 30 && until <= now + CHANGEOVER_WAIT_SECS);
    }

    /// The shim's wait, run for real with a stand-in `kache` that records its
    /// invocations: an invocation holds while the marker is newer than a live
    /// daemon's socket, and goes ahead once the socket is replaced, the
    /// marker goes, or there is no daemon.
    #[test]
    fn the_shim_waits_for_a_changing_daemon_and_then_goes_ahead() {
        use std::os::unix::fs::PermissionsExt as _;
        let root = Fixture(short_fixture("w"));
        let candidate = kache_fixture(root.path());
        std::fs::create_dir_all(&candidate.runtime).unwrap();
        let log = root.path().join("log");
        std::fs::write(
            &candidate.program,
            format!(
                "#!/bin/sh\nif [ \"$1\" = daemon ]; then echo start >> '{}'; exit 0; fi\necho compile >> '{}'\n",
                log.display(),
                log.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&candidate.program, std::fs::Permissions::from_mode(0o755))
            .unwrap();
        std::fs::write(&candidate.shim, candidate.shim_text().unwrap()).unwrap();
        std::fs::set_permissions(&candidate.shim, std::fs::Permissions::from_mode(0o700)).unwrap();
        let marker = candidate.runtime.join(CHANGEOVER_MARKER);
        // A socket file the way a daemon leaves one: bound, then closed.
        let bind = || {
            let _ = std::fs::remove_file(&candidate.socket);
            drop(std::os::unix::net::UnixListener::bind(&candidate.socket).unwrap());
        };
        let spawn = || {
            Command::new(&candidate.shim)
                .arg("rustc")
                .env_remove(KACHE_HINT_ENV)
                .spawn()
                .expect("run shim")
        };
        let compiles = || {
            std::fs::read_to_string(&log)
                .unwrap_or_default()
                .lines()
                .filter(|line| *line == "compile")
                .count()
        };
        let wait = |child: &mut std::process::Child, limit: Duration| {
            let deadline = Instant::now() + limit;
            loop {
                if let Some(status) = child.try_wait().unwrap() {
                    return Some(status);
                }
                if Instant::now() >= deadline {
                    return None;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        };

        // No marker: straight through.
        let mut child = spawn();
        assert!(wait(&mut child, Duration::from_secs(5)).unwrap().success());
        assert_eq!(compiles(), 1);

        // No daemon (no socket): the marker does not hold anything, and goes.
        std::fs::write(&marker, b"").unwrap();
        let mut child = spawn();
        assert!(wait(&mut child, Duration::from_secs(5)).unwrap().success());
        assert_eq!(compiles(), 2);
        assert!(!marker.exists());

        // A daemon older than the marker holds the invocation back.
        bind();
        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(&marker, b"").unwrap();
        let mut child = spawn();
        assert!(wait(&mut child, Duration::from_millis(2500)).is_none());
        assert_eq!(compiles(), 2, "the held invocation has not compiled");
        // The daemon is replaced: a socket newer than the marker (the shell's
        // `-nt` compares whole seconds on some systems).
        std::thread::sleep(Duration::from_millis(1100));
        bind();
        assert!(wait(&mut child, Duration::from_secs(5)).unwrap().success());
        assert_eq!(compiles(), 3);
        assert!(!marker.exists(), "the marker goes once the daemon is new");

        // Removing the marker lets a held invocation through as well.
        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(&marker, b"").unwrap();
        let mut child = spawn();
        assert!(wait(&mut child, Duration::from_millis(1500)).is_none());
        std::fs::remove_file(&marker).unwrap();
        assert!(wait(&mut child, Duration::from_secs(5)).unwrap().success());
        assert_eq!(compiles(), 4);
        assert!(
            std::fs::read_to_string(&log)
                .unwrap()
                .lines()
                .any(|line| line == "start"),
            "the daemon is still started before every invocation"
        );

        // The wait is over (the marker's time has passed) and the daemon is
        // still the old one, because a compile is still running: invocations
        // run their compiler directly, at once, and leave the marker alone,
        // so they never keep that daemon busy.
        let direct = root.path().join("direct");
        std::fs::write(
            &direct,
            format!("#!/bin/sh\necho direct >> '{}'\n", log.display()),
        )
        .unwrap();
        std::fs::set_permissions(&direct, std::fs::Permissions::from_mode(0o755)).unwrap();
        let directs = || {
            std::fs::read_to_string(&log)
                .unwrap()
                .lines()
                .filter(|line| *line == "direct")
                .count()
        };
        bind();
        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(&marker, b"1\n").unwrap();
        for round in 1..=3 {
            let mut child = Command::new(&candidate.shim)
                .arg(&direct)
                .env_remove(KACHE_HINT_ENV)
                .spawn()
                .expect("run shim");
            assert!(wait(&mut child, Duration::from_secs(5)).unwrap().success());
            assert_eq!(directs(), round, "the compiler ran directly");
            assert_eq!(compiles(), 4, "the cache was not asked");
            assert!(marker.exists(), "the marker stays until the daemon is new");
        }
        // The old daemon goes at last and a new one binds: the marker goes
        // with the next invocation, which uses the cache again.
        std::thread::sleep(Duration::from_millis(1100));
        bind();
        let mut child = spawn();
        assert!(wait(&mut child, Duration::from_secs(5)).unwrap().success());
        assert_eq!(compiles(), 5);
        assert!(!marker.exists());
    }

    /// The change-over the contract describes, with real Kache on a private
    /// store: one daemon per store follows a changed limit, builds keep
    /// working while it does, and a build that started before the change
    /// (its shim is the same file) never trims to the old limit afterwards.
    #[test]
    fn real_kache_a_changed_size_is_picked_up_by_the_running_daemon_and_builds_that_started_before()
    {
        let Some(program) = executable_on_path("kache") else {
            eprintln!("skipping real Kache test: kache not on PATH");
            return;
        };
        let rustc = executable_on_path("rustc").expect("rustc on PATH");
        let root = Fixture(short_fixture("l"));
        let store = root.path().join("c");
        // About 0.6 MB of static data per crate, so two crates pass the old
        // limit's trigger (110% of 1 MiB) and stay far below the new one.
        let source = |name: &str, fill: u8| {
            let path = root.path().join(name);
            std::fs::write(
                &path,
                format!("pub static DATA: [u8; 600000] = [{fill}; 600000];\n"),
            )
            .expect("source");
            path
        };
        let one = source("one.rs", 1);
        let two = source("two.rs", 2);
        let old_limit = 1 << 20;
        let new_limit = GIB;

        let scratch = root.path().join("o");
        owner_only_dir(&scratch, 0o700);
        let runtime = scratch.join("k");
        if runtime.join(SOCKET_NAME).as_os_str().len() >= KACHE_SOCKET_PATH_LIMIT {
            eprintln!("skipping real Kache test: socket path too long");
            return;
        }
        let run = Run::launch(
            &program,
            &store,
            scratch,
            StoreLimit::from_config(old_limit),
            runtime.clone(),
        );
        let first_daemon = run.daemon_pid();
        let marker = store.join("auto-gc-backoff.json");
        let stamp = store.join("auto-gc-check.stamp");
        let clear = || {
            let _ = std::fs::remove_file(&marker);
            let _ = std::fs::remove_file(&stamp);
        };
        let wait_for_marker = |present: bool, wait: Duration| {
            let deadline = Instant::now() + wait;
            while marker.exists() != present && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(100));
            }
            marker.exists() == present
        };

        // Control: under the old limit, storing past 110% of it makes the
        // daemon sweep. `auto-gc-backoff.json` is what an automatic sweep
        // that could not finish leaves behind (Kache 2.5.0); the check stamp
        // is cleared so a check is due.
        let built = run.compile(&rustc, &one, "a");
        assert!(
            wait_for_marker(true, Duration::from_secs(20)),
            "the old limit makes its daemon sweep"
        );
        clear();

        // The user changes the size: the same runtime, daemon and shim, and a
        // config that differs only in its limit.
        let changed = candidate_at(
            program.clone(),
            store.clone(),
            Some(StoreLimit::from_config(new_limit)),
            runtime.clone(),
        );
        assert_eq!(changed.shim, run.kache.shim);
        changed.prepare().expect("the changed limit is written");

        // Kache's config reload retires the daemon once no request is
        // running; builds meanwhile are never refused or changed. Each one
        // restarts a missing daemon through the unchanged shim.
        let deadline = Instant::now() + Duration::from_secs(90);
        let mut compiles = 0;
        loop {
            assert!(Instant::now() < deadline, "the daemon never reloaded");
            compiles += 1;
            assert_eq!(
                run.compile(&rustc, &one, &format!("r{compiles}")),
                built,
                "a build during the change-over is unaffected"
            );
            if run.daemon_pid() != first_daemon && run.signal_daemon(0) {
                break;
            }
            std::thread::sleep(Duration::from_millis(500));
        }
        assert_eq!(run.reported_limit(), new_limit);

        // A build that started before the change stores another entry through
        // the same shim. The store is over the old trigger and far under the
        // new limit, and nothing sweeps it down to the old one.
        clear();
        let other = run.compile(&rustc, &two, "b");
        assert_ne!(other, built);
        assert!(
            !wait_for_marker(true, Duration::from_secs(3)),
            "no sweep to the old limit after the change"
        );
        assert_eq!(run.compile(&rustc, &one, "c"), built, "still restored");
    }

    /// A compiler stand-in that, for the compile itself (not Kache's
    /// dependency-info prepass), announces itself and then waits for
    /// `release`, for a minute at most, before running `rustc`: a build held
    /// in flight for as long as the test wants.
    fn held_compiler(dir: &Path, name: &str, rustc: &Path) -> (PathBuf, PathBuf, PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        // Kache takes a program named `rustc` for the compiler.
        let own = dir.join(name);
        std::fs::create_dir(&own).expect("held compiler directory");
        let started = own.join("started");
        let release = own.join("release");
        let script = own.join("rustc");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\ncase \"$*\" in *--emit=dep-info,metadata,link*)\n  : > '{}'\n  \
                 n=0\n  while [ ! -e '{}' ] && [ $n -lt 1200 ]; do n=$((n + 1)); sleep 0.05; done;;\n\
                 esac\nexec '{}' \"$@\"\n",
                started.display(),
                release.display(),
                rustc.display()
            ),
        )
        .expect("held compiler");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
            .expect("held compiler is executable");
        (script, started, release)
    }

    /// The shim of the previous version, which a build that started before an
    /// upgrade is still running: the current one without the change-over wait,
    /// under its old name, for the same runtime and daemon.
    fn previous_version_shim(kache: &Kache) -> PathBuf {
        use std::os::unix::fs::PermissionsExt as _;
        let text = kache.shim_text().expect("shim text");
        let from = text.find("if [ -e ").expect("the change-over wait");
        let end = "\nfi\nstart_daemon";
        let removal = from + text[from..].find("\nrm -f ").expect("its last step");
        let to = removal + text[removal..].find(end).expect("its end") + end.len();
        let previous = format!("{}start_daemon{}", &text[..from], &text[to..]);
        let name = kache.shim.file_name().unwrap().to_str().unwrap();
        let path =
            kache
                .runtime
                .join(name.replacen(&format!("shim-v{SHIM_VERSION}-"), "shim-v6-", 1));
        assert_ne!(path, kache.shim);
        std::fs::write(&path, previous).expect("previous shim");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))
            .expect("previous shim mode");
        path
    }

    /// Sets its flag when dropped, so a failing test ends the builds it queued.
    struct StopWhenDone<'a>(&'a std::sync::atomic::AtomicBool);

    impl Drop for StopWhenDone<'_> {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// The change-over under load, with real Kache on a private store: two
    /// compiles are running when the size changes, and new builds keep
    /// arriving without a pause. The running compiles finish with the right
    /// output; the new ones wait at the shim, so the daemon goes quiet as soon
    /// as the running ones end and reloads, however much work is queued; and
    /// the old size sweeps nothing again after the one sweep that the compile
    /// which began under it asks for.
    #[test]
    fn real_kache_builds_held_across_a_changed_size_finish_and_the_daemon_still_reloads() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        let Some(program) = executable_on_path("kache") else {
            eprintln!("skipping real Kache test: kache not on PATH");
            return;
        };
        let rustc = executable_on_path("rustc").expect("rustc on PATH");
        let root = Fixture(short_fixture("h"));
        let store = root.path().join("c");
        let source = |name: &str, fill: u8, len: usize| {
            let path = root.path().join(name);
            std::fs::write(
                &path,
                format!("pub static DATA: [u8; {len}] = [{fill}; {len}];\n"),
            )
            .expect("source");
            path
        };
        // Two crates of about 0.6 MB pass the old limit's trigger (110% of
        // 1 MiB) and stay far under the new one.
        let one = source("one.rs", 1, 600_000);
        let two = source("two.rs", 2, 600_000);
        let held_one = source("held1.rs", 3, 1_000);
        let held_two = source("held2.rs", 4, 1_000);
        let (slow_one, started_one, release_one) = held_compiler(root.path(), "slow1", &rustc);
        let (slow_two, started_two, release_two) = held_compiler(root.path(), "slow2", &rustc);
        let old_limit = 1 << 20;
        let new_limit = GIB;

        let scratch = root.path().join("o");
        owner_only_dir(&scratch, 0o700);
        let runtime = scratch.join("k");
        if runtime.join(SOCKET_NAME).as_os_str().len() >= KACHE_SOCKET_PATH_LIMIT {
            eprintln!("skipping real Kache test: socket path too long");
            return;
        }
        let run = Run::launch(
            &program,
            &store,
            scratch,
            StoreLimit::from_config(old_limit),
            runtime.clone(),
        );
        let first_daemon = run.daemon_pid();
        let marker = store.join("auto-gc-backoff.json");
        let stamp = store.join("auto-gc-check.stamp");
        let clear = || {
            let _ = std::fs::remove_file(&marker);
            let _ = std::fs::remove_file(&stamp);
        };
        let wait_for = |what: &dyn Fn() -> bool, wait: Duration| {
            let deadline = Instant::now() + wait;
            while !what() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(50));
            }
            what()
        };

        // Control: the old limit makes its daemon sweep once the store is
        // past 110% of it.
        let built = run.compile(&rustc, &one, "a");
        assert!(
            wait_for(&|| marker.exists(), Duration::from_secs(20)),
            "the old limit makes its daemon sweep"
        );
        clear();

        let previous = previous_version_shim(&run.kache);
        let streamed = AtomicUsize::new(0);
        let stop = AtomicBool::new(false);
        let (first, second) = std::thread::scope(|scope| {
            // Two builds are running when the user changes the size.
            let first = scope.spawn(|| run.compile(&slow_one, &held_one, "h1"));
            let second = scope.spawn(|| run.compile(&slow_two, &held_two, "h2"));
            assert!(
                wait_for(
                    &|| started_one.exists() && started_two.exists(),
                    Duration::from_secs(20)
                ),
                "both builds are in flight"
            );
            let changed = candidate_at(
                program.clone(),
                store.clone(),
                Some(StoreLimit::from_config(new_limit)),
                runtime.clone(),
            );
            changed.prepare().expect("the changed limit is written");
            assert!(
                runtime.join(CHANGEOVER_MARKER).exists(),
                "a running daemon is to be replaced"
            );

            let stop_when_done = StopWhenDone(&stop);

            // New builds arrive without a pause from here on. Each waits for
            // the daemon to be replaced instead of keeping it busy.
            // One of them is a build that started before an upgrade, which
            // still runs the previous version's shim; that is sent to the
            // current one when the size changes.
            let stream = |shim: &Path, tag: &'static str| {
                let shim = shim.to_path_buf();
                let (run, rustc, one, built) = (&run, &rustc, &one, &built);
                let (streamed, stop) = (&streamed, &stop);
                scope.spawn(move || {
                    let mut count = 0;
                    while !stop.load(Ordering::SeqCst) {
                        count += 1;
                        let output = run.compile_via(&shim, rustc, one, &format!("{tag}{count}"));
                        assert_eq!(
                            output, *built,
                            "a build queued for the change-over is right"
                        );
                        streamed.fetch_add(1, Ordering::SeqCst);
                    }
                })
            };
            let streams = [stream(&run.kache.shim, "s"), stream(&previous, "p")];
            std::thread::sleep(Duration::from_secs(3));
            assert_eq!(streamed.load(Ordering::SeqCst), 0, "new builds wait");

            // The first running build ends; the second still keeps the
            // daemon busy for longer than Kache's reload check (15 s), so
            // the daemon neither reloads nor lets new builds through.
            std::fs::write(&release_one, b"").expect("release the first build");
            let first = first.join().expect("first build thread");
            assert!(!first.is_empty(), "the build held across the change builds");
            // The one thing still holding the old size is that build's own
            // wrapper, which read the file before the change: it asks for a
            // sweep when it stores, and the daemon, still the old one, makes
            // it. That is the whole of it.
            assert!(
                wait_for(&|| marker.exists(), Duration::from_secs(20)),
                "the build that began under the old size asks for its sweep"
            );
            clear();
            std::thread::sleep(Duration::from_secs(18));
            assert_eq!(
                run.daemon_pid_now(),
                Some(first_daemon),
                "still the old daemon"
            );
            assert_eq!(streamed.load(Ordering::SeqCst), 0, "new builds still wait");
            assert!(!marker.exists(), "the old size trimmed the store again");

            // Nothing is running any more once the second build ends: the
            // daemon reloads and the queued builds go through on the new one.
            std::fs::write(&release_two, b"").expect("release the second build");
            let second = second.join().expect("second build thread");
            assert!(
                !second.is_empty(),
                "the build held through the change builds"
            );
            assert_ne!(first, second);
            assert!(
                wait_for(
                    &|| {
                        run.daemon_pid_now().is_some_and(|pid| pid != first_daemon)
                            && streamed.load(Ordering::SeqCst) > 2
                    },
                    Duration::from_secs(90)
                ),
                "the daemon reloads and the queued builds finish"
            );
            drop(stop_when_done);
            for stream in streams {
                stream.join().expect("queued builds");
            }
            (first, second)
        });

        assert!(run.signal_daemon(0), "the new daemon is running");
        assert_eq!(run.reported_limit(), new_limit);
        assert!(
            !runtime.join(CHANGEOVER_MARKER).exists(),
            "the change-over marker is gone"
        );
        clear();
        assert_ne!(run.compile(&rustc, &two, "y"), built);
        assert!(
            !wait_for(&|| marker.exists(), Duration::from_secs(3)),
            "no sweep to the old limit after the reload"
        );
        assert_eq!(run.compile(&rustc, &held_one, "x1"), first, "kept");
        assert_eq!(run.compile(&rustc, &held_two, "x2"), second, "kept");
    }

    /// The change-over when a compile outlasts the wait, with real Kache on a
    /// private store: once the wait is over, new builds run their compiler
    /// directly, so they neither keep the old daemon busy nor wait; they still
    /// finish with the right output, nothing sweeps to the old size, and as
    /// soon as the long compile ends the daemon reloads and the cache is back.
    #[test]
    fn real_kache_a_compile_that_outlasts_the_wait_does_not_keep_the_old_daemon_going() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        let Some(program) = executable_on_path("kache") else {
            eprintln!("skipping real Kache test: kache not on PATH");
            return;
        };
        let rustc = executable_on_path("rustc").expect("rustc on PATH");
        let root = Fixture(short_fixture("t"));
        let store = root.path().join("c");
        let source = |name: &str, fill: u8, len: usize| {
            let path = root.path().join(name);
            std::fs::write(
                &path,
                format!("pub static DATA: [u8; {len}] = [{fill}; {len}];\n"),
            )
            .expect("source");
            path
        };
        let one = source("one.rs", 1, 600_000);
        let two = source("two.rs", 2, 600_000);
        let long = source("long.rs", 3, 1_000);
        let (slow, started, release) = held_compiler(root.path(), "slow", &rustc);

        let scratch = root.path().join("o");
        owner_only_dir(&scratch, 0o700);
        let runtime = scratch.join("k");
        if runtime.join(SOCKET_NAME).as_os_str().len() >= KACHE_SOCKET_PATH_LIMIT {
            eprintln!("skipping real Kache test: socket path too long");
            return;
        }
        let run = Run::launch(
            &program,
            &store,
            scratch,
            StoreLimit::from_config(1 << 20),
            runtime.clone(),
        );
        let first_daemon = run.daemon_pid();
        let marker = store.join("auto-gc-backoff.json");
        let wait_for = |what: &dyn Fn() -> bool, wait: Duration| {
            let deadline = Instant::now() + wait;
            while !what() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(50));
            }
            what()
        };
        // The store is over the old limit's trigger before the change, and
        // the sweep that makes is over.
        let built = run.compile(&rustc, &one, "a");
        run.compile(&rustc, &two, "b");
        assert!(wait_for(&|| marker.exists(), Duration::from_secs(20)));
        let _ = std::fs::remove_file(&marker);
        let _ = std::fs::remove_file(store.join("auto-gc-check.stamp"));

        // What the compiler makes with no cache at all.
        let direct = {
            let out = root.path().join("direct");
            std::fs::create_dir(&out).expect("direct output");
            let status = Command::new(&rustc)
                .args(["--crate-name", "demo", "--crate-type", "lib"])
                .arg("--emit=dep-info,metadata,link")
                .arg(&one)
                .arg("--out-dir")
                .arg(&out)
                .current_dir(&run.scratch)
                .env("TMPDIR", &run.scratch)
                .status()
                .expect("direct compile");
            assert!(status.success());
            std::fs::read(out.join("libdemo.rlib")).expect("direct library")
        };
        let streamed = AtomicUsize::new(0);
        let stop = AtomicBool::new(false);
        let long_build = std::thread::scope(|scope| {
            let long_build = scope.spawn(|| run.compile(&slow, &long, "long"));
            assert!(
                wait_for(&|| started.exists(), Duration::from_secs(20)),
                "the long build is in flight"
            );
            let changed = candidate_at(
                program.clone(),
                store.clone(),
                Some(StoreLimit::from_config(GIB)),
                runtime.clone(),
            );
            // The new builds wait four seconds, which the long build outlasts.
            changed.prepare_waiting(4).expect("the changed limit");
            let stop_when_done = StopWhenDone(&stop);
            let stream = scope.spawn(|| {
                let mut count = 0;
                while !stop.load(Ordering::SeqCst) {
                    count += 1;
                    let output = run.compile(&rustc, &one, &format!("s{count}"));
                    // Restored from the cache, or compiled directly.
                    assert!(
                        output == built || output == direct,
                        "a build after the wait is right"
                    );
                    streamed.fetch_add(1, Ordering::SeqCst);
                }
            });
            assert!(
                wait_for(
                    &|| streamed.load(Ordering::SeqCst) >= 5,
                    Duration::from_secs(60)
                ),
                "builds go on once the wait is over"
            );
            // Well past Kache's 15-second check, with the long build running
            // and builds streaming: the daemon is the old one, nothing has
            // swept to the old size, and the marker waits for the daemon.
            std::thread::sleep(Duration::from_secs(17));
            assert_eq!(run.daemon_pid_now(), Some(first_daemon));
            assert!(!marker.exists(), "nothing swept to the old size");
            assert!(runtime.join(CHANGEOVER_MARKER).exists());
            let before = streamed.load(Ordering::SeqCst);
            assert!(before >= 10, "builds kept finishing: {before}");

            // The long build ends, the daemon has nothing left to wait for.
            std::fs::write(&release, b"").expect("release the long build");
            let long_build = long_build.join().expect("long build thread");
            assert_ne!(long_build.len(), 0);
            assert!(
                wait_for(
                    &|| {
                        run.daemon_pid_now().is_some_and(|pid| pid != first_daemon)
                            && !runtime.join(CHANGEOVER_MARKER).exists()
                    },
                    Duration::from_secs(90)
                ),
                "the daemon reloads and the marker goes"
            );
            drop(stop_when_done);
            stream.join().expect("streamed builds");
            long_build
        });

        assert_eq!(run.reported_limit(), GIB);
        assert_eq!(run.compile(&rustc, &long, "again"), long_build, "kept");
        assert_eq!(run.compile(&rustc, &one, "last"), built);
    }

    #[test]
    fn real_kache_python3_child_helper() {
        let Some(shim) = std::env::var_os("OXIDE_TEST_PY3_KACHE_SHIM") else {
            return;
        };
        let rustc = std::env::var_os("OXIDE_TEST_PY3_RUSTC").expect("rustc env");
        let main_rs = std::env::var_os("OXIDE_TEST_PY3_MAIN_RS").expect("main.rs env");
        let out_dir = std::env::var_os("OXIDE_TEST_PY3_OUT_DIR").expect("out dir env");
        let cwd = std::env::var_os("OXIDE_TEST_PY3_CWD").expect("cwd env");
        let tmp = std::env::var_os("OXIDE_TEST_PY3_TMP").expect("tmp env");

        #[cfg(target_os = "macos")]
        {
            let sdk = std::env::var_os("SDKROOT").unwrap_or_default();
            assert!(
                sdk.to_string_lossy().ends_with("/SDKs/MacOSX.sdk"),
                "expected /usr/bin/python3 to inject MacOSX.sdk SDKROOT, got {sdk:?}"
            );
            assert!(
                crate::apple_launcher_env::inherited_sdkroot_is_leaked(),
                "expected Apple launcher quartet to be detected"
            );
            assert!(
                daemon_inherited_env("SDKROOT").is_none(),
                "shared Kache daemon must not inherit leaked SDKROOT"
            );
        }

        let mut cmd = Command::new(&shim);
        cmd.arg(&rustc)
            .args(["--crate-name", "demo", "--crate-type", "bin"])
            .arg("--emit=dep-info,metadata,link")
            .arg(&main_rs)
            .arg("--out-dir")
            .arg(&out_dir)
            .current_dir(&cwd)
            .env("TMPDIR", &tmp)
            .env("TMP", &tmp)
            .env("TEMP", &tmp)
            .env_remove(KACHE_HINT_ENV);
        crate::apple_launcher_env::sanitize_command(&mut cmd);
        let output = cmd.output().expect("compile linked crate through shim");
        assert!(
            output.status.success(),
            "python3-launched build failed:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !stderr.contains("xcodebuild"),
            "unexpected xcodebuild output:\n{stderr}"
        );
    }

    #[test]
    fn real_kache_restores_plain_shell_linked_crate_from_apple_python3_without_xcodebuild() {
        #[cfg(not(target_os = "macos"))]
        {
            eprintln!("skipping real Kache Apple python3 test: macOS only");
        }

        #[cfg(target_os = "macos")]
        {
            use std::os::unix::fs::PermissionsExt as _;
            struct Stop {
                kache: PathBuf,
                config: PathBuf,
                cache: PathBuf,
                runtime: PathBuf,
                socket: PathBuf,
            }

            impl Stop {
                fn command(&self, args: &[&str]) -> Command {
                    let mut cmd = Command::new(&self.kache);
                    for (name, _) in std::env::vars_os() {
                        if name.to_string_lossy().starts_with("KACHE_") {
                            cmd.env_remove(name);
                        }
                    }
                    cmd.args(args)
                        .env("KACHE_CONFIG", &self.config)
                        .env("KACHE_HOST_CONFIG", "")
                        .env("KACHE_CACHE_DIR", &self.cache)
                        .env("KACHE_RUNTIME_DIR", &self.runtime)
                        .env("KACHE_SOCKET_PATH", &self.socket);
                    cmd
                }

                fn stats(&self) -> (u64, u64) {
                    let out = self
                        .command(&["stats", "--last-build", "--json"])
                        .output()
                        .expect("kache stats");
                    assert!(
                        out.status.success(),
                        "{}",
                        String::from_utf8_lossy(&out.stderr)
                    );
                    let stats: serde_json::Value =
                        serde_json::from_slice(&out.stdout).expect("stats JSON");
                    let hits = stats["report"]["summary"]["local_hits"]
                        .as_u64()
                        .unwrap_or(0);
                    let misses = stats["report"]["summary"]["misses"].as_u64().unwrap_or(0);
                    (hits, misses)
                }
            }

            impl Drop for Stop {
                fn drop(&mut self) {
                    let _ = self.command(&["daemon", "stop"]).output();
                }
            }

            let python3 = Path::new("/usr/bin/python3");
            if !std::fs::metadata(python3)
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            {
                eprintln!("skipping real Kache Apple python3 test: /usr/bin/python3 absent");
                return;
            }
            let Some(real_kache) =
                std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
                    .map(|dir| dir.join("kache"))
                    .find(|path| {
                        std::fs::metadata(path)
                            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
                    })
            else {
                eprintln!("skipping real Kache Apple python3 test: kache not on PATH");
                return;
            };
            let Some(real_rustc) =
                std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
                    .map(|dir| dir.join("rustc"))
                    .find(|path| {
                        std::fs::metadata(path)
                            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
                    })
            else {
                eprintln!("skipping real Kache Apple python3 test: rustc not on PATH");
                return;
            };

            let nonce = std::process::id() % 983;
            let root_path = crate::test_fixture::task_scratch_dir().join(format!("p{nonce}"));
            if root_path.exists() {
                let _ = std::fs::remove_dir_all(&root_path);
            }
            std::fs::create_dir(&root_path).expect("short real-Kache python3 fixture");
            let root = Fixture(root_path);
            let runtime = root.path().join("r");
            let socket = runtime.join("k.sock");
            if socket.as_os_str().as_bytes().len() >= KACHE_SOCKET_PATH_LIMIT {
                eprintln!(
                    "skipping real Kache Apple python3 test: socket path too long ({})",
                    socket.display()
                );
                return;
            }

            let candidate = Kache {
                program: real_kache.clone(),
                cache: root.path().join("c"),
                runtime: runtime.clone(),
                daemon_tmp: runtime.join("tmp"),
                config: runtime.join("kache.toml"),
                socket: socket.clone(),
                shim: runtime.join(format!("shim-v{SHIM_VERSION}-py3")),
                max_size: None,
            };
            let stop = Stop {
                kache: real_kache,
                config: candidate.config.clone(),
                cache: candidate.cache.clone(),
                runtime: candidate.runtime.clone(),
                socket: candidate.socket.clone(),
            };

            let ws = root.path().join("w");
            let tmp1 = root.path().join("t1");
            let tmp2 = root.path().join("t2");
            let out1 = root.path().join("o1");
            let out2 = root.path().join("o2");
            let bin_dir = root.path().join("b");
            for dir in [&ws, &tmp1, &tmp2, &out1, &out2, &bin_dir] {
                owner_only_dir(dir, 0o700);
            }
            let main_rs = ws.join("main.rs");
            std::fs::write(&main_rs, "fn main() { println!(\"ok\"); }\n").expect("main.rs");

            // Recording xcrun shim ahead of /usr/bin on PATH so we can prove
            // Kache never queries the leaked CLT SDKROOT and xcrun never fails
            // into xcodebuild.
            let xcrun_log = root.path().join("xcrun.log");
            let xcrun_shim = bin_dir.join("xcrun");
            std::fs::write(
                &xcrun_shim,
                format!(
                    "#!/bin/sh\n/usr/bin/xcrun \"$@\"\nstatus=$?\nprintf 'status=%s sdkroot=%s args=%s\\n' \"$status\" \"${{SDKROOT-}}\" \"$*\" >> '{}'\nexit \"$status\"\n",
                    xcrun_log.display()
                ),
            )
            .expect("xcrun shim");
            std::fs::set_permissions(&xcrun_shim, std::fs::Permissions::from_mode(0o755))
                .expect("chmod xcrun shim");

            let inherited_path = std::env::var_os("PATH").unwrap_or_default();
            let mut path_entries = vec![bin_dir];
            path_entries.extend(std::env::split_paths(&inherited_path));
            let joined_path = std::env::join_paths(path_entries).expect("join PATH");

            candidate.prepare().expect("prepare");

            // 1. Plain-shell build of a linked binary crate populates the
            // private Kache store.
            let mut plain = Command::new(&candidate.shim);
            plain
                .arg(&real_rustc)
                .args(["--crate-name", "demo", "--crate-type", "bin"])
                .arg("--emit=dep-info,metadata,link")
                .arg(&main_rs)
                .arg("--out-dir")
                .arg(&out1)
                .current_dir(&ws)
                .env("PATH", &joined_path)
                .env("TMPDIR", &tmp1)
                .env("TMP", &tmp1)
                .env("TEMP", &tmp1)
                .env_remove("SDKROOT")
                .env_remove("CPATH")
                .env_remove("LIBRARY_PATH")
                .env_remove("MANPATH")
                .env_remove("DEVELOPER_DIR")
                .env_remove(KACHE_HINT_ENV);
            let plain_out = plain.output().expect("plain-shell compile");
            assert!(
                plain_out.status.success(),
                "{}",
                String::from_utf8_lossy(&plain_out.stderr)
            );
            assert!(out1.join("demo").is_file(), "plain-shell binary missing");

            let (hits_before, misses_before) = stop.stats();
            let _ = std::fs::remove_file(&xcrun_log);

            // 2. Same linked binary build started from Apple's /usr/bin/python3
            // must restore from Kache without starting xcodebuild.
            let mut py = Command::new(python3);
            py.args([
                "-c",
                "import os, subprocess, sys; sdk = os.environ.get('SDKROOT', ''); assert sdk.endswith('/SDKs/MacOSX.sdk'), sdk; sys.exit(subprocess.call(sys.argv[1:]))",
            ])
            .arg(std::env::current_exe().expect("current_exe"))
            .args([
                "--exact",
                "wrapper::tests::real_kache_python3_child_helper",
                "--nocapture",
            ])
            .env("PATH", &joined_path)
            .env("OXIDE_TEST_PY3_KACHE_SHIM", &candidate.shim)
            .env("OXIDE_TEST_PY3_RUSTC", &real_rustc)
            .env("OXIDE_TEST_PY3_MAIN_RS", &main_rs)
            .env("OXIDE_TEST_PY3_OUT_DIR", &out2)
            .env("OXIDE_TEST_PY3_CWD", &ws)
            .env("OXIDE_TEST_PY3_TMP", &tmp2)
            .env("TMPDIR", &tmp2)
            .env("TMP", &tmp2)
            .env("TEMP", &tmp2)
            .env_remove("SDKROOT")
            .env_remove("CPATH")
            .env_remove("LIBRARY_PATH")
            .env_remove("MANPATH")
            .env_remove("DEVELOPER_DIR");
            let py_out = py.output().expect("python3-launched compile");
            assert!(
                py_out.status.success(),
                "python3 helper failed:\nstdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&py_out.stdout),
                String::from_utf8_lossy(&py_out.stderr)
            );
            assert!(out2.join("demo").is_file(), "restored binary missing");

            let (hits_after, misses_after) = stop.stats();
            assert!(
                hits_after > hits_before,
                "expected Kache hit from /usr/bin/python3 build (before: hits={hits_before} misses={misses_before}; after: hits={hits_after} misses={misses_after})"
            );
            assert_eq!(
                misses_after, misses_before,
                "expected no new Kache miss from /usr/bin/python3 build (before: hits={hits_before} misses={misses_before}; after: hits={hits_after} misses={misses_after})"
            );

            let xcresults: Vec<_> = std::fs::read_dir(&tmp2)
                .expect("read tmp2")
                .filter_map(Result::ok)
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .filter(|name| name.contains("xcresult"))
                .collect();
            assert!(
                xcresults.is_empty(),
                "xcodebuild wrote error bundles into TMPDIR: {xcresults:?}"
            );

            if let Ok(log) = std::fs::read_to_string(&xcrun_log) {
                assert!(
                    !log.contains("/Library/Developer/CommandLineTools/SDKs/MacOSX.sdk"),
                    "xcrun must not receive leaked CLT SDKROOT:\n{log}"
                );
                for line in log.lines() {
                    assert!(
                        line.starts_with("status=0 "),
                        "xcrun failed (would trigger xcodebuild): {line}"
                    );
                }
            }
        }
    }

    #[test]
    fn kache_setup_lock_refuses_a_symlink_without_touching_its_target() {
        let root = Fixture::new("lock-symlink");
        let cache = root.path().join("cache");
        let target = root.path().join("lock-target");
        let lock = root.path().join(".cache.oxide-lock");
        std::fs::write(&target, b"keep this target").expect("lock target");
        symlink(&target, &lock).expect("symlink lock entry");

        let error = private_cache_dir(&cache).expect_err("symlink lock is refused");
        assert!(
            error.starts_with("cannot open Kache setup lock:"),
            "symlink must be rejected by open: {error}"
        );
        assert!(!cache.exists(), "setup must not create the cache directory");
        assert_eq!(
            std::fs::read(&target).expect("read lock target"),
            b"keep this target"
        );
        assert_eq!(std::fs::read_link(&lock).expect("read symlink"), target);
    }

    #[test]
    fn kache_setup_lock_refuses_a_fifo_without_blocking() {
        const CHILD_CACHE_ENV: &str = "OXIDE_TEST_KACHE_FIFO_CACHE";
        const CHILD_MARKER: &str = "fifo-child-entered";

        if let Some(cache) = std::env::var_os(CHILD_CACHE_ENV) {
            let cache = PathBuf::from(cache);
            std::fs::write(
                cache.parent().expect("cache parent").join(CHILD_MARKER),
                b"entered",
            )
            .expect("mark FIFO test child entry");
            let error = private_cache_dir(&cache).expect_err("FIFO lock is refused");
            assert!(
                error.starts_with("cannot open Kache setup lock:"),
                "FIFO must be rejected by open: {error}"
            );
            return;
        }

        let root = Fixture::new("lock-fifo");
        let cache = root.path().join("cache");
        let lock = root.path().join(".cache.oxide-lock");
        create_fifo(&lock);

        let mut child = Command::new(std::env::current_exe().expect("test executable"))
            .args([
                "--exact",
                "wrapper::tests::kache_setup_lock_refuses_a_fifo_without_blocking",
                "--nocapture",
            ])
            .env(CHILD_CACHE_ENV, &cache)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn bounded FIFO test child");
        let status = wait_child_with_timeout(&mut child, Duration::from_secs(5));
        assert!(status.success(), "FIFO test child failed: {status}");
        assert_eq!(
            std::fs::read(root.path().join(CHILD_MARKER)).expect("child ran the FIFO case"),
            b"entered"
        );
    }

    fn kache_fixture(root: &Path) -> Kache {
        let runtime = root.join("runtime");
        Kache {
            program: root.join("kache"),
            cache: root.join("cache"),
            daemon_tmp: runtime.join("tmp"),
            config: runtime.join("kache.toml"),
            socket: runtime.join("k.sock"),
            shim: runtime.join("shim-test"),
            runtime,
            max_size: None,
        }
    }

    /// A fixture directory short enough to hold a Unix socket under `TMPDIR`.
    fn short_fixture(prefix: &str) -> PathBuf {
        let path = crate::test_fixture::task_scratch_dir()
            .join(format!("{prefix}{}", std::process::id() % 997));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir(&path).expect("short fixture directory");
        path
    }

    fn executable_on_path(name: &str) -> Option<PathBuf> {
        use std::os::unix::fs::PermissionsExt as _;
        std::env::split_paths(&std::env::var_os("PATH")?)
            .map(|dir| dir.join(name))
            .find(|path| {
                std::fs::metadata(path)
                    .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            })
    }

    fn owner_only_dir(path: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir(path).expect("Kache test directory");
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
            .expect("Kache test directory mode");
    }

    fn recorded_env(path: &Path) -> std::collections::BTreeMap<String, String> {
        std::fs::read_to_string(path)
            .expect("read recorded env")
            .lines()
            .filter_map(|line| {
                line.split_once('=')
                    .map(|(name, value)| (name.to_owned(), value.to_owned()))
            })
            .collect()
    }

    fn comparable_recorded_env(
        env: &std::collections::BTreeMap<String, String>,
    ) -> std::collections::BTreeMap<String, String> {
        env.iter()
            .filter(|(name, _)| !matches!(name.as_str(), "PWD" | "SHLVL" | "_"))
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect()
    }

    #[test]
    fn runtime_without_marker_is_recovered_and_the_cache_is_active() {
        let root = Fixture::new("runtime-recover");
        let candidate = kache_fixture(root.path());
        // macOS's /tmp cleaner removed the marker, config and shim; the
        // owner-only runtime directory survived.
        owner_only_dir(&candidate.runtime, 0o700);

        candidate.prepare().expect("runtime marker is recovered");

        assert_eq!(
            std::fs::read(candidate.runtime.join(".oxide-kache-v1")).expect("recovered marker"),
            b"oxide kache store v1\n"
        );
        assert!(candidate.config.exists(), "config is rewritten");
        assert!(candidate.shim.exists(), "shim is rewritten");
        candidate.inspect().expect("recovered state inspects clean");
    }

    #[test]
    fn runtime_with_a_wrong_marker_still_refuses() {
        use std::os::unix::fs::PermissionsExt;
        let root = Fixture::new("runtime-wrong-marker");
        let candidate = kache_fixture(root.path());
        owner_only_dir(&candidate.runtime, 0o700);
        let marker = candidate.runtime.join(".oxide-kache-v1");
        std::fs::write(&marker, b"someone else's marker\n").expect("wrong marker");
        std::fs::set_permissions(&marker, std::fs::Permissions::from_mode(0o600))
            .expect("wrong marker mode");

        let error = private_runtime_dir(&candidate.runtime).expect_err("wrong marker refuses");
        assert!(error.contains("no valid Oxide ownership marker"), "{error}");
        assert_eq!(
            std::fs::read(&marker).expect("wrong marker is kept"),
            b"someone else's marker\n"
        );
    }

    #[test]
    fn runtime_with_the_wrong_mode_is_refused_without_a_marker() {
        let root = Fixture::new("runtime-wrong-mode");
        let candidate = kache_fixture(root.path());
        owner_only_dir(&candidate.runtime, 0o755);

        let error = private_runtime_dir(&candidate.runtime).expect_err("wrong mode refuses");
        assert!(error.contains("must be an owner-only directory"), "{error}");
        assert!(!candidate.runtime.join(".oxide-kache-v1").exists());
    }

    #[test]
    fn runtime_symlink_without_marker_is_refused_without_marking_its_target() {
        use std::os::unix::fs::symlink;
        let root = Fixture::new("runtime-symlink");
        let candidate = kache_fixture(root.path());
        let target = root.path().join("symlink-target");
        owner_only_dir(&target, 0o700);
        symlink(&target, &candidate.runtime).expect("runtime symlink");

        private_runtime_dir(&candidate.runtime).expect_err("runtime symlink refuses");
        assert!(!target.join(".oxide-kache-v1").exists());
    }

    #[test]
    fn store_without_its_marker_still_refuses() {
        let root = Fixture::new("store-no-marker");
        let store = root.path().join("cache");
        owner_only_dir(&store, 0o700);

        let error = private_cache_dir(&store).expect_err("unmarked store refuses");
        assert!(
            error.starts_with("cannot verify Kache store marker:"),
            "{error}"
        );
        assert!(!store.join(".oxide-kache-v1").exists());
    }

    #[test]
    fn host_configuration_must_be_provably_absent() {
        let scratch = crate::test_fixture::temp_dir()
            .join(format!("oxide-kache-host-{}", std::process::id()));
        std::fs::create_dir(&scratch).unwrap();
        let missing = scratch.join("config.toml");
        assert!(check_host_config(&missing).is_ok());
        std::fs::write(&missing, "[cache]\n").unwrap();
        assert!(check_host_config(&missing)
            .unwrap_err()
            .contains("host config exists"));
        assert!(check_host_config(&missing.join("child"))
            .unwrap_err()
            .contains("cannot inspect"));
        std::fs::remove_dir_all(scratch).unwrap();
    }

    #[test]
    fn only_exactly_one_keeps_the_wrapper() {
        assert_eq!(Policy::from_value(None), Policy::Bypass);
        assert_eq!(Policy::from_value(os("1")), Policy::Keep);
        for other in ["", "0", "true", "yes", " 1", "1 ", "01"] {
            assert_eq!(
                Policy::from_value(os(other)),
                Policy::BypassIgnoringOptIn,
                "{other:?}"
            );
        }
    }

    #[test]
    fn inherited_wrapper_follows_cargo_precedence() {
        let files: &'static [(&'static str, &'static str)] = &[
            ("/w/.cargo/config.toml", "[build]\njobs = 2\n"),
            (
                "/home/config.toml",
                "[build]\nrustc-wrapper = \"/opt/homebrew/bin/sccache\"\n",
            ),
        ];
        let paths: Vec<PathBuf> = files.iter().map(|(name, _)| PathBuf::from(name)).collect();
        let found = |environment, configs: &[&str], build| {
            let configs: Vec<String> = configs.iter().map(|value| (*value).to_owned()).collect();
            inherited_from(
                environment,
                Ok(configs),
                build,
                Ok(paths.clone()),
                reader(files),
            )
        };
        assert_eq!(found(None, &[], None), sccache("/home/config.toml"));
        assert_eq!(
            found(
                os("/opt/homebrew/bin/sccache"),
                &["build.rustc-wrapper='x'"],
                None
            ),
            sccache("RUSTC_WRAPPER")
        );
        assert_eq!(found(os(""), &[], None), Inherited::None);
        assert_eq!(
            found(
                None,
                &[
                    "build.rustc-wrapper='first'",
                    "build.rustc-wrapper='/opt/homebrew/bin/sccache'"
                ],
                os("other")
            ),
            sccache("--config")
        );
        assert_eq!(
            found(None, &["net.offline=true"], os("/opt/homebrew/bin/sccache")),
            sccache("CARGO_BUILD_RUSTC_WRAPPER")
        );
        assert_eq!(found(None, &[], os("")), Inherited::None);
    }

    #[test]
    fn the_nearest_config_file_wins_and_unreadable_layers_are_unknown() {
        let files: &'static [(&'static str, &'static str)] = &[
            ("/w/.cargo/config.toml", "build.rustc-wrapper = \"near\"\n"),
            ("/home/config.toml", "[build]\nrustc-wrapper = \"far\"\n"),
        ];
        let paths: Vec<PathBuf> = files.iter().map(|(name, _)| PathBuf::from(name)).collect();
        assert_eq!(
            inherited_from(None, Ok(Vec::new()), None, Ok(paths.clone()), reader(files)),
            Inherited::Named {
                program: "near".to_owned(),
                source: "/w/.cargo/config.toml".to_owned()
            }
        );
        let cases: [(&'static [(&'static str, &'static str)], &str); 3] = [
            (&[("/a", "not = [toml")], "/a cannot be read"),
            (
                &[("/a", "include = \"other.toml\"\n")],
                "/a includes another config file",
            ),
            (
                &[("/a", "build.rustc-wrapper = 3\n")],
                "/a sets it to a non-string",
            ),
        ];
        for (files, why) in cases {
            assert_eq!(
                inherited_from(
                    None,
                    Ok(Vec::new()),
                    None,
                    Ok(vec![PathBuf::from("/a")]),
                    reader(files)
                ),
                Inherited::Unknown(why.to_owned())
            );
        }
        assert_eq!(
            inherited_from(
                None,
                Ok(vec!["build.rustc-wrapper".to_owned()]),
                None,
                Ok(Vec::new()),
                reader(&[])
            ),
            Inherited::Unknown("a --config value Oxide cannot parse".to_owned())
        );
        assert_eq!(
            inherited_from(None, Ok(Vec::new()), None, Ok(Vec::new()), reader(&[])),
            Inherited::None
        );
        // A layer that cannot be classified is unknown, never absent, and only
        // at its own precedence: an earlier source still answers first.
        assert_eq!(
            inherited_from(
                None,
                Ok(Vec::new()),
                None,
                Err("Cargo config /w/.cargo/config is not a regular file".to_owned()),
                reader(&[])
            ),
            Inherited::Unknown("Cargo config /w/.cargo/config is not a regular file".to_owned())
        );
        assert_eq!(
            inherited_from(
                os("/opt/homebrew/bin/sccache"),
                Err("a --config value is not valid UTF-8".to_owned()),
                None,
                Ok(Vec::new()),
                reader(&[])
            ),
            sccache("RUSTC_WRAPPER")
        );
    }

    #[test]
    fn config_files_follow_cargos_choice_of_one_file_per_directory() {
        let base = crate::test_fixture::task_scratch_dir();
        let root = base.join(format!("oxide-wrapper-files-{}", std::process::id()));
        let cwd = root.join("work/app");
        let home = root.join("cargo-home");
        let write = |path: PathBuf, text: &str| {
            std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
            std::fs::write(path, text).expect("write");
        };
        // Both names in the working directory and in the home: Cargo reads
        // `config`, so an empty wrapper in the ignored `.toml` must not hide
        // the one Cargo uses.
        write(
            cwd.join(".cargo/config.toml"),
            "build.rustc-wrapper = \"\"\n",
        );
        write(
            cwd.join(".cargo/config"),
            "build.rustc-wrapper = \"near\"\n",
        );
        write(root.join("work/.cargo/config.toml"), "build.jobs = 1\n");
        write(home.join("config.toml"), "build.rustc-wrapper = \"\"\n");
        write(home.join("config"), "build.rustc-wrapper = \"far\"\n");
        let found = |cwd: &Path| {
            let files = config_files(cwd, &home).expect("the layers are classified");
            let named = inherited_from(None, Ok(Vec::new()), None, Ok(files.clone()), |path| {
                cargo_home::read_config(path)
            });
            (files, named)
        };
        let (files, named) = found(&cwd);
        assert_eq!(files.first(), Some(&cwd.join(".cargo/config")));
        assert!(files.contains(&root.join("work/.cargo/config.toml")));
        assert_eq!(files.last(), Some(&home.join("config")));
        assert!(!files
            .iter()
            .any(|file| file == &cwd.join(".cargo/config.toml")));
        assert!(!files.contains(&home.join("config.toml")));
        assert_eq!(
            named,
            Inherited::Named {
                program: "near".to_owned(),
                source: shown(&cwd.join(".cargo/config").display().to_string())
            }
        );
        let (_, named) = found(&root.join("work"));
        assert_eq!(
            named,
            Inherited::Named {
                program: "far".to_owned(),
                source: shown(&home.join("config").display().to_string())
            }
        );
        // The home is not read twice when an ancestor's `.cargo` is the home.
        let files = config_files(&cwd, &cwd.join(".cargo")).expect("the layers are classified");
        assert_eq!(
            files
                .iter()
                .filter(|file| **file == cwd.join(".cargo/config"))
                .count(),
            1
        );
        std::fs::remove_dir_all(&root).expect("cleanup");
    }

    #[test]
    fn config_values_stop_at_the_separator() {
        let args: Vec<OsString> = [
            "check",
            "--config",
            "a=1",
            "--config=b=2",
            "--",
            "--config",
            "c=3",
        ]
        .iter()
        .map(OsString::from)
        .collect();
        assert_eq!(config_values(&args).unwrap(), ["a=1", "b=2"]);
        // A value Cargo would read is reported, never silently dropped.
        let non_utf8 = vec![
            OsString::from("check"),
            OsString::from("--config"),
            OsString::from(std::ffi::OsStr::from_bytes(b"a=\xff")),
        ];
        assert_eq!(
            config_values(&non_utf8).unwrap_err(),
            "a --config value is not valid UTF-8"
        );
        let non_utf8_equals = vec![OsString::from(std::ffi::OsStr::from_bytes(
            b"--config=a=\xff",
        ))];
        assert_eq!(
            config_values(&non_utf8_equals).unwrap_err(),
            "a --config value is not valid UTF-8"
        );
        assert_eq!(
            config_values(&[OsString::from("--config")]).unwrap(),
            Vec::<String>::new()
        );
    }

    #[test]
    fn shown_names_are_one_bounded_line() {
        assert_eq!(
            shown("/opt/homebrew/bin/sccache"),
            "/opt/homebrew/bin/sccache"
        );
        assert_eq!(shown("a\nb"), "a\\nb");
        let long = shown(&"x".repeat(500));
        assert_eq!(long.chars().count(), MAX_SHOWN + 1);
        assert!(long.ends_with('…'));
    }

    #[test]
    fn summary_and_status_name_the_policy() {
        let named = sccache("/home/config.toml");
        let unknown = Inherited::Unknown("/a cannot be read".to_owned());
        assert_eq!(summary(Policy::Bypass, &Inherited::None), None);
        assert_eq!(
            summary(Policy::Bypass, &named).as_deref(),
            Some("rustc wrapper bypassed: /opt/homebrew/bin/sccache")
        );
        assert_eq!(
            summary(Policy::Bypass, &unknown).as_deref(),
            Some("any rustc wrapper bypassed (inherited one unknown: /a cannot be read)")
        );
        let kept = summary(Policy::Keep, &named).unwrap_or_default();
        assert!(kept.starts_with("rustc wrapper active: /opt/homebrew/bin/sccache, unqualified"));
        let ignored = summary(Policy::BypassIgnoringOptIn, &named).unwrap_or_default();
        assert!(ignored.starts_with("rustc wrapper bypassed:"), "{ignored}");
        assert!(ignored.contains("is not 1, so ignored"), "{ignored}");
        assert_eq!(
            status_line(Policy::Bypass, &named),
            "rustc wrapper: inherited /opt/homebrew/bin/sccache (from /home/config.toml); bypassed for oxide builds"
        );
        assert_eq!(
            status_line(Policy::Bypass, &Inherited::None),
            "rustc wrapper: inherited none; bypassed for oxide builds"
        );
        assert!(status_line(Policy::Keep, &unknown)
            .starts_with("rustc wrapper: inherited unknown (/a cannot be read); kept"));
    }
}
