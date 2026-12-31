//! Cross-checkout freshness gate (W-8).
//!
//! Cargo 1.95.0–1.100.0 key workspace units by relative path and treat an
//! input as fresh when its mtime is not newer than the unit's dep-info. A
//! slot shared by two checkouts therefore needs the second checkout's Cargo
//! inputs to look newer than the slot's last build. Each slot records its
//! last compile origin; before Cargo runs on another checkout's slot, the
//! gate reads the slot's compiled unit fingerprints (`CheckDepInfo` dep-info
//! inputs, build-script `RerunIfChanged` paths, and whole-package files only
//! where a build script recorded `Precalculated`), maps origin-checkout paths
//! to the current checkout, intersects today's candidate set with that input
//! set, and sets mtime to now only on those inputs that are not newer than
//! the build anchor. Files outside Cargo's input set are never touched. If
//! the slot's inputs cannot be established with confidence, sharing is
//! refused rather than falling back to a broad touch. File contents, Cargo
//! fingerprints and the slot are never modified. Inputs outside Git or
//! ignored by it are not covered. A symlink to a directory is an entry keyed
//! by its target text, and the files it reaches are entries of their own.
//! Only a [verified Cargo release](VERIFIED_CARGO) shares a slot; any other
//! keeps it with one checkout.

mod metadata_inputs;
mod slot_inputs;

use crate::cache_wait::{CacheWait, Expiry};
use crate::cargo_lock;
use crate::cli::Resolution;
use crate::MIB;
use serde::{Deserialize, Deserializer, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{CString, OsString};
use std::fs;
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Dirty files in one checkout and uncertain paths per slot. Beyond this the
/// gate refuses and the slot stays checkout-affine.
pub const MAX_PATHS: usize = 4096;
/// Files listed for the path-change step, counted across the superproject and
/// every initialized submodule.
const MAX_LISTED: usize = 200_000;
/// Declared submodules (gitlinks) the gate classifies. Depth is one.
pub const MAX_SUBMODULES: usize = 32;
/// Each `git` call: stdout bytes and lifetime. Runaway output or a call that
/// outlives its slice refuses the slot rather than yielding a partial
/// fingerprint.
const MAX_GIT_BYTES: u64 = 16 * MIB;
const GIT_CALL_TIME: Duration = Duration::from_secs(30);
/// Time after the child is reaped for pipes still held by anything it started
/// to close. A reader that misses it is detached: the gate refuses the slot
/// rather than waiting past its own clock.
const GIT_SETTLE_TIME: Duration = Duration::from_secs(2);
/// One snapshot or prepare: cumulative `git` work. The invocation count can
/// bind before the submodule cap; exhaustion refuses the slot.
const MAX_GIT_CALLS: usize = 64;
const GIT_TOTAL_TIME: Duration = Duration::from_secs(60);
/// A submodule's `.git` file, a `gitdir:` pointer.
const MAX_DOT_GIT_BYTES: u64 = 64 * 1024;
/// The mode Git records for a submodule in the index and in a tree.
const GITLINK_MODE: &str = "160000";
/// Version written with a content record that includes submodule state.
/// Version 0 (or a missing field) predates submodule coverage.
pub const CONTENT_VERSION: u32 = 1;
/// `cargo metadata` output and lifetime for the path-change step.
pub(crate) const MAX_METADATA_BYTES: u64 = 64 * MIB;
const MAX_METADATA_ERROR_BYTES: u64 = 64 * 1024;
const METADATA_TIME: Duration = Duration::from_secs(60);
const DELETED: &str = "deleted";
pub const LIMIT_NOTE: &str = "inputs outside Git or ignored by it are not checked";
/// Cargo's wording when `--locked` or `--frozen` stops it creating or
/// updating the lock file.
const LOCK_REFUSAL: &str = "was passed to prevent this";
/// Exact Cargo releases (`cargo -V` prefixes) whose rules the gate relies
/// on were checked against pinned Cargo source and fixture runs (oxide#091):
/// the `path_mtime <= reference_mtime` freshness rule, workspace-relative
/// unit paths, `cargo metadata` format 1, the lock and unknown `-Z` refusal
/// wording, stable `build.build-dir` and the legacy `deps/` / `incremental/`
/// layout. Cargo 1.100.0 (oxide#334) was checked the same way, with the
/// build-dir layout v2 that it defaults to (see `cargo_layout`). Any other
/// release, older, newer or unknown, never shares a slot.
pub(crate) const VERIFIED_CARGO: [&str; 6] = [
    "cargo 1.95.0 (f2d3ce0bd ",
    "cargo 1.96.1 (356927216 ",
    crate::cargo_layout::CARGO_1_97_1,
    "cargo 1.98.1 (797e8a9bc ",
    "cargo 1.99.1 (5f94df478 ",
    crate::cargo_layout::CARGO_1_100_0,
];

/// Why the gate did not vouch for a slot.
#[derive(Debug)]
pub enum Refusal {
    /// The slot's history cannot be reconciled with this checkout: the
    /// command builds cold.
    Unvouched(String),
    /// Cargo refused the command's own `--locked` or `--frozen` request.
    /// Plain Cargo fails the same way, so the command ends with Cargo's
    /// message and exit code instead of building cold.
    Lock { code: u8, message: String },
    /// The gate's metadata call gave up waiting while another process held
    /// Cargo's package-cache lock exclusively. The slot is not vouched for,
    /// and no other slot that shares this Cargo home is tried: they wait on
    /// the same lock. The command ends with this report.
    CacheLock(String),
    /// The gate's metadata call is waiting behind a process that keeps Cargo's
    /// package-cache lock. Nothing in the slot changed: the command gives it
    /// back unrefused and goes on waiting before its next lease.
    ReturnSlot,
}

impl From<String> for Refusal {
    fn from(reason: String) -> Self {
        Self::Unvouched(reason)
    }
}

impl From<&str> for Refusal {
    fn from(reason: &str) -> Self {
        Self::Unvouched(reason.to_owned())
    }
}

/// One declared Git submodule's worktree state at snapshot time. Only these
/// two states are covered; anything else refuses the slot.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum SubmoduleState {
    /// Positively absent, or an empty real directory with no `.git` entry:
    /// the gitlink was never initialized.
    #[serde(rename = "uninit")]
    Uninitialized,
    /// Initialized at the declared commit. `head` is the child's `HEAD` and
    /// `raw` a framed digest of its ordered cached paths and raw blob IDs,
    /// so the same commit reached through different bytes still differs.
    Exact { head: String, raw: String },
}

/// One checkout's content: HEAD's tree, the Git blob digest of every file
/// that differs from it (tracked changes and untracked files Git does not
/// ignore), and the state of every declared submodule. Paths are relative to
/// the repository top level.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
pub struct Content {
    pub tree: String,
    pub dirty: BTreeMap<String, String>,
    /// Every gitlink the index and `HEAD` declare, in path order. A written
    /// record always carries this field, even when it is empty. Legacy
    /// records that lack it parse as empty but never vouch for a checkout
    /// that declares submodules.
    pub submodules: BTreeMap<String, SubmoduleState>,
    /// Whether the parsed record carried submodule state at all. Every fresh
    /// snapshot sets it; only a record that predates the field leaves it
    /// false. Never serialized, because writing always includes the field.
    #[serde(skip)]
    has_submodules: bool,
}

/// A content record's on-disk shape, kept apart only to tell a missing
/// `submodules` field apart from an empty one.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ContentRecord {
    tree: String,
    dirty: BTreeMap<String, String>,
    #[serde(default)]
    submodules: Option<BTreeMap<String, SubmoduleState>>,
}

impl<'de> Deserialize<'de> for Content {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let record = ContentRecord::deserialize(deserializer)?;
        Ok(Self {
            tree: record.tree,
            dirty: record.dirty,
            has_submodules: record.submodules.is_some(),
            submodules: record.submodules.unwrap_or_default(),
        })
    }
}

/// What a slot last compiled.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Origin {
    /// Canonical workspace root of the compiling checkout.
    pub checkout: PathBuf,
    pub content: Content,
    /// The record's content schema. Version 0 (or a missing field) predates
    /// submodule state, so it never vouches for a checkout with gitlinks.
    #[serde(default)]
    pub content_version: u32,
    /// Nanoseconds since the epoch, taken after Cargo's group was empty, so
    /// no unit in the slot has a newer dep-info.
    pub anchor_ns: u64,
    /// Paths whose compiled form in the slot may not match `content`: every
    /// path that differed at an earlier command (a command need not rebuild
    /// every unit) or changed while Cargo ran. The compiling checkout's own
    /// copies are already newer than any such unit, so they are refreshed
    /// only when another checkout takes the slot.
    pub uncertain: BTreeSet<String>,
}

/// What a slot's last command recorded.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Built {
    /// Git content the gate can reconcile with another checkout.
    Content(Origin),
    /// Every build since the slot was created came from this checkout, without
    /// a trusted Git content record. Only this checkout reuses it, under
    /// Cargo's own checks; it is never shared.
    Affine(PathBuf),
}

/// The slot's history as the leasing command found it.
#[derive(Clone, Debug)]
pub enum Prior {
    /// A new slot: nothing compiled yet.
    Fresh,
    /// The last command recorded this and nothing ran since.
    Known(Built),
    /// A command died after Cargo started or could not record its build, or
    /// the slot predates the gate. Nothing says what it holds, so it is never
    /// reused: the command evicts it and builds cold.
    Unknown,
}

impl Prior {
    /// The other checkout whose content this slot holds, if any.
    pub fn foreign(&self, checkout: &Path) -> Option<PathBuf> {
        match self {
            Self::Known(Built::Content(origin)) if origin.checkout != checkout => {
                Some(origin.checkout.clone())
            }
            Self::Known(Built::Affine(owner)) if owner != checkout => Some(owner.clone()),
            _ => None,
        }
    }

    /// What the slot keeps when Cargo never ran.
    pub fn unchanged(&self) -> Option<Built> {
        match self {
            Self::Known(built) => Some(built.clone()),
            Self::Fresh | Self::Unknown => None,
        }
    }
}

/// The gate's work before Cargo, kept to record the new origin afterwards.
pub struct Gate {
    /// `None`: a checkout without Git content or verified Cargo; the slot
    /// stays affine.
    before: Option<(PathBuf, Content)>,
    /// Parsed `HEAD` gitlinks for `before.tree`, reused in `finish` only when
    /// `HEAD^{tree}` is unchanged.
    head_gitlinks: BTreeMap<String, String>,
    /// Paths that differed from the prior origin.
    changed: BTreeSet<String>,
    carried: BTreeSet<String>,
    /// The slot was last compiled by another checkout.
    pub cross: bool,
    pub refreshed: usize,
    pub packages: usize,
    /// Why Cargo will run without the freshness gate and how to enable it.
    disabled: Option<String>,
}

impl Gate {
    fn affine() -> Self {
        Self {
            before: None,
            head_gitlinks: BTreeMap::new(),
            changed: BTreeSet::new(),
            carried: BTreeSet::new(),
            cross: false,
            refreshed: 0,
            packages: 0,
            disabled: None,
        }
    }

    pub fn disabled_notice(&self) -> Option<&str> {
        self.disabled.as_deref()
    }

    fn without_gate(reason: &str, fix: &str) -> Self {
        let reason = reason.split_whitespace().collect::<Vec<_>>().join(" ");
        Self {
            disabled: Some(format!(
                "freshness gate off: {reason}. This unshared slot relies on Cargo's timestamps. {fix}"
            )),
            ..Self::affine()
        }
    }

    /// Text for the summary line when the gate refreshed inputs.
    pub fn describe(&self) -> Option<String> {
        if self.cross {
            Some(format!(
                "freshness gate refreshed {} file(s) from another checkout's build ({} package(s) for the path change); {LIMIT_NOTE}",
                self.refreshed, self.packages
            ))
        } else if self.refreshed > 0 {
            Some(format!(
                "freshness gate refreshed {} file(s)",
                self.refreshed
            ))
        } else {
            None
        }
    }

    /// What to record once Cargo's group is empty, or `None` when nothing
    /// can be trusted (the next command then evicts the slot).
    pub fn finish(self, checkout: &Path) -> Option<Built> {
        let anchor_ns = now_ns();
        let Some((top, before)) = self.before else {
            return Some(Built::Affine(checkout.to_path_buf()));
        };
        let mut git = Git::new();
        let after =
            snapshot_with_cached_head(&top, &mut git, Some((&before.tree, &self.head_gitlinks)))
                .ok()?
                .content;
        let mut uncertain = self.carried;
        uncertain.extend(self.changed);
        uncertain.extend(differing(&mut git, &top, &before, &after).ok()?);
        if uncertain.len() > MAX_PATHS {
            return None;
        }
        Some(Built::Content(Origin {
            checkout: checkout.to_path_buf(),
            content: after,
            content_version: CONTENT_VERSION,
            anchor_ns,
            uncertain,
        }))
    }
}

/// Run the gate for `checkout` before Cargo. `build_dir` is the leased slot's
/// Cargo build directory, read when reconciling another checkout's build.
/// `request` is the guarded command's resolution request (`cli::resolution`).
/// `wait` is the command's whole package-cache lock wait so far.
/// An error means the caller must not run Cargo on the slot.
pub fn prepare(
    checkout: &Path,
    build_dir: &Path,
    prior: &Prior,
    request: &Resolution,
    wait: &mut CacheWait,
    metadata_probe: &mut MetadataProbe,
) -> Result<Gate, Refusal> {
    match prior {
        Prior::Unknown => Err(Refusal::Unvouched(
            "the slot has no trusted build record".to_owned(),
        )),
        Prior::Known(Built::Affine(owner)) if owner == checkout => Ok(Gate::without_gate(
            "this slot was built without the gate",
            "Use a verified Cargo and a committed Git checkout with generated files such as `/target` ignored, then run `oxide clean --slots` to enable the gate.",
        )),
        Prior::Known(Built::Affine(_)) => Err(Refusal::Unvouched(
            "the slot holds another checkout's unshared build".to_owned(),
        )),
        // Nothing compiled yet: a checkout without Git content, or whose
        // Cargo is unverified, stays affine.
        Prior::Fresh => Ok(match verified_cargo() {
            Err(reason) => Gate::without_gate(
                &reason,
                "Switch to a verified Cargo release, then run `oxide clean --slots` to enable the gate.",
            ),
            Ok(_) => match snapshot(checkout) {
                Ok(snapshot) => Gate {
                    before: Some((snapshot.top, snapshot.content)),
                    head_gitlinks: snapshot.head_gitlinks,
                    ..Gate::affine()
                },
                Err(reason) => Gate::without_gate(
                    &reason,
                    "Use a committed Git checkout and fix the snapshot error (for generated files, ignore paths such as `/target`), then run `oxide clean --slots` to enable the gate.",
                ),
            },
        }),
        Prior::Known(Built::Content(origin)) => {
            let mut git = Git::new();
            let current = snapshot_with(checkout, &mut git)?;
            compatible(origin, &current.content)?;
            let changed = differing(&mut git, &current.top, &origin.content, &current.content)?;
            let cross = origin.checkout != checkout;
            // Within one checkout no listing refreshes what a changed link now
            // reaches, so a link to a directory that changed refuses here.
            if !cross {
                for path in &changed {
                    if links_to_directory(&current.top, path)? {
                        return Err(format!(
                            "{path} is a symlink to a directory that changed; the gate does not cover what it reaches"
                        )
                        .into());
                    }
                }
            }
            // Refreshing relies on Cargo's rules; an unchanged repeat does not.
            let (packages, refreshed) = if cross {
                let cargo_version = verified_cargo()?;
                let metadata = metadata_probe.read(checkout, request, wait, &cargo_version)?;
                let (count, files) = cross_checkout_files(
                    &mut git, &current, checkout, build_dir, origin, &changed, metadata,
                )?;
                let refreshed = refresh(
                    &current.top,
                    &files,
                    origin.anchor_ns,
                    &current.content.submodules,
                )?;
                (count, refreshed)
            } else {
                if !changed.is_empty() {
                    verified_cargo()?;
                }
                // A changed gitlink is a directory: its path is skipped below,
                // and an initialized child's own tracked files carry the change.
                let mut refresh_paths = changed.clone();
                for path in &changed {
                    if let Some(SubmoduleState::Exact { .. }) = current.content.submodules.get(path)
                    {
                        if let Some(files) = current.children.get(path) {
                            refresh_paths.extend(files.iter().cloned());
                        }
                    }
                }
                let refreshed = refresh(
                    &current.top,
                    &refresh_paths,
                    origin.anchor_ns,
                    &current.content.submodules,
                )?;
                (0, refreshed)
            };
            Ok(Gate {
                before: Some((current.top, current.content)),
                head_gitlinks: current.head_gitlinks,
                changed,
                carried: origin.uncertain.clone(),
                cross,
                refreshed,
                packages,
                disabled: None,
            })
        }
    }
}

/// A content record vouches for a checkout only when its schema covers what
/// the checkout declares. A record without submodule state, and a checkout
/// with gitlinks, are not equivalent even when both maps are empty: version 0
/// predates the field, and a version-1 record that omitted it is treated the
/// same way.
fn compatible(origin: &Origin, current: &Content) -> Result<(), Refusal> {
    if !matches!(origin.content_version, 0 | CONTENT_VERSION) {
        return Err("the slot's content record has an unknown version".into());
    }
    if current.submodules.is_empty()
        || (origin.content_version == CONTENT_VERSION && origin.content.has_submodules)
    {
        Ok(())
    } else {
        Err("the slot's origin lacks submodule state".into())
    }
}

/// `cargo -V` in the inherited working directory, where the guarded Cargo
/// and the gate's metadata call resolve their toolchain (a member's
/// `rust-toolchain.toml` included), never the workspace root.
fn version_command() -> Command {
    let mut command = Command::new(crate::CARGO);
    command.arg("-V");
    command
}

/// The first `cargo -V` line of the command's own Cargo when it is a
/// [verified release](VERIFIED_CARGO); otherwise why not.
pub(crate) fn verified_cargo() -> Result<String, String> {
    let mut command = version_command();
    command.stdin(Stdio::null()).stderr(Stdio::null());
    let output = crate::budget::output(&mut command)
        .map_err(|error| format!("could not start Cargo: {error}"))?;
    let version = String::from_utf8_lossy(&output.stdout)
        .lines()
        .next()
        .unwrap_or_default()
        .trim()
        .to_owned();
    if !output.status.success() || version.is_empty() {
        return Err("Cargo did not report its version".to_owned());
    }
    if is_verified(&version) {
        Ok(version)
    } else {
        Err(format!("{version} is not a Cargo release Oxide verified"))
    }
}

fn is_verified(version: &str) -> bool {
    VERIFIED_CARGO
        .iter()
        .any(|prefix| version.starts_with(prefix))
}

fn now_ns() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX)
        })
}

/// Bounded access to the `git` binary for one snapshot or prepare.
///
/// Every call carries `GIT_OPTIONAL_LOCKS=0`, `GIT_TERMINAL_PROMPT=0`,
/// `-c submodule.recurse=0` and `-c core.fsmonitor=false`: reading the index
/// never rewrites it, no credential prompt can block, no Git command descends
/// into a submodule, and no configured fsmonitor hook or daemon runs (and so
/// none can inherit the pipes or extend the call). Each call is bound in
/// lifetime; the whole context is bound in wall wait, total stdout and
/// invocation count. Output readers are attached to channels and share one
/// settle window drawn from that budget, so a pipe held by a process Git
/// started can never hold the gate past its clock. Exhaustion is a refusal,
/// never a partial fingerprint. There is no `submodule` subcommand, network or
/// config write.
struct Git {
    calls: usize,
    waited: Duration,
    bytes: u64,
    call_time: Duration,
    total_time: Duration,
    settle_time: Duration,
}

/// One `git` invocation: no index write, no prompt, no submodule recursion and
/// no configured fsmonitor hook or daemon.
fn git_command(dir: &Path, args: &[&str]) -> Command {
    let mut command = Command::new("git");
    command
        .args(["-c", "submodule.recurse=0", "-c", "core.fsmonitor=false"])
        .args(args)
        .current_dir(dir)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0");
    crate::guidance::remove_git_environment(&mut command);
    command
}

impl Git {
    fn new() -> Self {
        Self {
            calls: 0,
            waited: Duration::ZERO,
            bytes: 0,
            call_time: GIT_CALL_TIME,
            total_time: crate::budget::clamp(GIT_TOTAL_TIME),
            settle_time: GIT_SETTLE_TIME,
        }
    }

    /// Charge one call's stdout against the cumulative budget. The design's
    /// 16 MiB is a limit for one snapshot or prepare, not only a per-call cap.
    fn charge(&mut self, bytes: u64) -> Result<(), String> {
        self.bytes = self.bytes.saturating_add(bytes);
        if self.bytes > MAX_GIT_BYTES {
            return Err(format!(
                "the gate's git output exceeded {MAX_GIT_BYTES} bytes"
            ));
        }
        Ok(())
    }

    fn run(&mut self, dir: &Path, args: &[&str], input: Option<&[u8]>) -> Result<Vec<u8>, String> {
        let name = args.first().copied().unwrap_or("");
        if self.calls >= MAX_GIT_CALLS {
            return Err(format!(
                "the gate needs more than {MAX_GIT_CALLS} git calls"
            ));
        }
        let remaining = self.total_time.saturating_sub(self.waited);
        if remaining.is_zero() {
            return Err("the gate's git time budget is exhausted".to_owned());
        }
        self.calls += 1;
        // One absolute deadline covers execution and settlement: the
        // per-call cap intersected with the cumulative remainder.
        let limit = self.call_time.min(remaining);
        let output = run_bounded(name, git_command(dir, args), input, limit, self.settle_time)?;
        self.waited = self.waited.saturating_add(output.waited);
        self.charge(output.stdout.len() as u64)?;
        if output.failed {
            return Err(format!(
                "git {name} failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        if output.overflow {
            return Err(format!(
                "git {name} printed more than {MAX_GIT_BYTES} bytes"
            ));
        }
        Ok(output.stdout)
    }

    /// Run independent read-only `git` commands in parallel while charging
    /// every call against the same invocation, byte and wall-time budgets.
    fn run_parallel(&mut self, dir: &Path, commands: &[&[&str]]) -> Result<Vec<Vec<u8>>, String> {
        if self.calls.saturating_add(commands.len()) > MAX_GIT_CALLS {
            return Err(format!(
                "the gate needs more than {MAX_GIT_CALLS} git calls"
            ));
        }
        let remaining = self.total_time.saturating_sub(self.waited);
        if remaining.is_zero() {
            return Err("the gate's git time budget is exhausted".to_owned());
        }
        self.calls += commands.len();
        let limit = self.call_time.min(remaining);
        let settle_time = self.settle_time;
        let started = Instant::now();
        let results: Vec<Result<BoundedOutput, String>> = std::thread::scope(|scope| {
            let handles: Vec<_> = commands
                .iter()
                .map(|args| {
                    let name = args.first().copied().unwrap_or("");
                    scope.spawn(move || {
                        run_bounded(name, git_command(dir, args), None, limit, settle_time)
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| {
                    handle
                        .join()
                        .unwrap_or_else(|_| Err("git worker thread panicked".to_owned()))
                })
                .collect()
        });
        self.waited = self.waited.saturating_add(started.elapsed());
        let mut outputs = Vec::with_capacity(results.len());
        for (args, result) in commands.iter().zip(results) {
            let name = args.first().copied().unwrap_or("");
            let output = result?;
            self.charge(output.stdout.len() as u64)?;
            if output.failed {
                return Err(format!(
                    "git {name} failed: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                ));
            }
            if output.overflow {
                return Err(format!(
                    "git {name} printed more than {MAX_GIT_BYTES} bytes"
                ));
            }
            outputs.push(output.stdout);
        }
        Ok(outputs)
    }
}

/// One bounded child's settled output.
struct BoundedOutput {
    stdout: Vec<u8>,
    overflow: bool,
    stderr: Vec<u8>,
    /// The child exited non-zero, or its input could not be written.
    failed: bool,
    /// Wall wait spent on the exit and on draining the pipes.
    waited: Duration,
}

/// Run one child in its own process group under a single absolute deadline.
///
/// The exit wait and every pipe drain share that deadline, so a descendant
/// that keeps a pipe open cannot extend the call. On timeout the whole group is
/// killed and its leader reaped within a finite bound, so nothing the child
/// started outlives it. A timeout is reported as itself, never as a later
/// pipe-settle error.
fn run_bounded(
    name: &str,
    mut command: Command,
    input: Option<&[u8]>,
    limit: Duration,
    settle_time: Duration,
) -> Result<BoundedOutput, String> {
    use std::os::unix::process::CommandExt;
    let mut child = command
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .map_err(|error| format!("could not start git: {error}"))?;
    let writer = match input {
        None => None,
        Some(bytes) => {
            let mut stdin = child.stdin.take().ok_or("git stdin was not captured")?;
            let bytes = bytes.to_vec();
            let (sender, receiver) = mpsc::channel();
            std::thread::spawn(move || {
                let _ = sender.send(stdin.write_all(&bytes));
            });
            Some(receiver)
        }
    };
    let stdout = child.stdout.take().ok_or("git stdout was not captured")?;
    let stderr = child.stderr.take().ok_or("git stderr was not captured")?;
    let (out_sender, out_receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = out_sender.send(read_capped(stdout, MAX_GIT_BYTES));
    });
    let (err_sender, err_receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = err_sender.send(read_capped(stderr, MAX_METADATA_ERROR_BYTES));
    });
    let started = Instant::now();
    let deadline = started + limit;
    let mut poll = Duration::from_micros(200);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) if Instant::now() >= deadline => {
                // Our own child: the group KILL closes its pipes unless
                // something it started still holds them. Those readers are
                // detached, so the gate keeps its own clock.
                crate::describe::stop_group_and_reap(&mut child);
                break Err(format!("git {name} did not finish in time"));
            }
            Ok(None) => {
                std::thread::sleep(poll);
                poll = (poll * 2).min(Duration::from_millis(5));
            }
            Err(error) => break Err(format!("could not wait for git: {error}")),
        }
    };
    // A timeout (or a failed wait) is its own answer: it is never masked by a
    // later drain failure.
    let status = status?;
    let mut waited = started.elapsed();
    // One settle window for all three readers, never past the call's own
    // deadline: each wait takes only what remains of the same window, so
    // sequential waits cannot overrun it.
    let settling = Instant::now();
    let (out, err, written) = settle_pipes(
        deadline,
        settle_time,
        Instant::now,
        |left| out_receiver.recv_timeout(left),
        |left| err_receiver.recv_timeout(left),
        writer
            .as_ref()
            .map(|receiver| move |left| receiver.recv_timeout(left)),
    );
    waited = waited.saturating_add(settling.elapsed());
    if Instant::now() > deadline {
        return Err(format!("git {name} did not finish in time"));
    }
    let (stdout, overflow) = out
        .map_err(|_| format!("git {name} did not close its output in time"))?
        .map_err(|error| format!("cannot read git output: {error}"))?;
    let stderr = err
        .map_err(|_| format!("git {name} did not close its errors in time"))?
        .map_or_default(|(bytes, _)| bytes);
    let written = match written {
        None => Ok(()),
        Some(result) => {
            result.map_err(|_| format!("git {name} did not finish its input in time"))?
        }
    };
    Ok(BoundedOutput {
        stdout,
        overflow,
        stderr,
        failed: !status.success() || written.is_err(),
        waited,
    })
}

/// Give each pipe only what remains of one settlement window, capped by the
/// original call deadline. The clock is injectable for deadline tests.
fn settle_pipes<O, E, W>(
    deadline: Instant,
    settle_time: Duration,
    mut now: impl FnMut() -> Instant,
    out: impl FnOnce(Duration) -> O,
    err: impl FnOnce(Duration) -> E,
    written: Option<impl FnOnce(Duration) -> W>,
) -> (O, E, Option<W>) {
    let settle_deadline = (now() + settle_time).min(deadline);
    let out = out(settle_deadline.saturating_duration_since(now()));
    let err = err(settle_deadline.saturating_duration_since(now()));
    let written = written.map(|written| written(settle_deadline.saturating_duration_since(now())));
    (out, err, written)
}

fn utf8(bytes: Vec<u8>) -> Result<String, String> {
    String::from_utf8(bytes).map_err(|_| "git printed a non-UTF-8 path".to_owned())
}

fn nul_separated(bytes: Vec<u8>) -> Result<Vec<String>, String> {
    utf8(bytes).map(|text| {
        text.split('\0')
            .filter(|entry| !entry.is_empty())
            .map(str::to_owned)
            .collect()
    })
}

/// Repository top level, content and the tracked files of every initialized
/// submodule, for the checkout containing `path`.
struct Snapshot {
    top: PathBuf,
    content: Content,
    /// Parsed `HEAD` gitlinks for `content.tree`, reused by `Gate::finish`
    /// only when `HEAD^{tree}` is unchanged.
    head_gitlinks: BTreeMap<String, String>,
    /// Each `Exact` gitlink's cached tracked files, prefixed with its path.
    children: BTreeMap<String, Vec<String>>,
}

/// The repository's top level, its common Git directory and whether this
/// checkout is a linked worktree.
struct Roots {
    top: PathBuf,
    common: PathBuf,
    linked: bool,
}

/// Content for the checkout containing `path`, with a fresh Git budget.
fn snapshot(path: &Path) -> Result<Snapshot, String> {
    snapshot_with(path, &mut Git::new())
}

/// Content for the checkout containing `path`, on a caller's bounded Git
/// context so one prepare or finish shares one cumulative budget.
fn snapshot_with(path: &Path, git: &mut Git) -> Result<Snapshot, String> {
    snapshot_with_cached_head(path, git, None)
}

/// Like [`snapshot_with`], reusing `cached_head`'s parsed `HEAD` gitlink map
/// when `HEAD^{tree}` still equals the cached tree hash.
fn snapshot_with_cached_head(
    path: &Path,
    git: &mut Git,
    cached_head: Option<(&str, &BTreeMap<String, String>)>,
) -> Result<Snapshot, String> {
    let (roots, tree) = roots_and_tree(path, git)?;
    let top = roots.top.clone();
    // Reading status never rewrites the index, and `--ignore-submodules=none`
    // reports a submodule whose content, HEAD or index state differs.
    let status_args: &[&str] = &[
        "status",
        "--porcelain=v1",
        "-z",
        "--untracked-files=all",
        "--no-renames",
        "--ignore-submodules=none",
    ];
    let index_args: &[&str] = &["ls-files", "-z", "-v", "--stage"];
    let tree_args: &[&str] = &["ls-tree", "-r", "-z", "HEAD"];
    let cached_gitlinks = cached_head
        .filter(|(cached_tree, _)| *cached_tree == tree)
        .map(|(_, gitlinks)| gitlinks);
    let (status, index, head_gitlinks) = if let Some(cached) = cached_gitlinks {
        let mut outputs = git.run_parallel(&top, &[status_args, index_args])?;
        let index = nul_separated(outputs.pop().expect("ls-files output"))?;
        let status = outputs.pop().expect("status output");
        (status, index, cached.clone())
    } else {
        let mut outputs = git.run_parallel(&top, &[status_args, index_args, tree_args])?;
        let listing = nul_separated(outputs.pop().expect("ls-tree output"))?;
        let index = nul_separated(outputs.pop().expect("ls-files output"))?;
        let status = outputs.pop().expect("status output");
        let head = parse_head_gitlinks(&listing)?;
        (status, index, head)
    };
    let paths = status_paths(&nul_separated(status)?)?;
    let declared = declared_gitlinks_with_head(&index, &head_gitlinks)?;
    let mut symlinks: Option<BTreeSet<String>> = None;
    let mut submodules = BTreeMap::new();
    let mut children = BTreeMap::new();
    let mut listed = 0usize;
    for (path, expected) in &declared {
        let (state, files) = classify_submodule(git, &roots, path, expected)?;
        if let Some(files) = files {
            listed = listed.saturating_add(files.len());
            if listed > MAX_LISTED {
                return Err(format!("more than {MAX_LISTED} tracked submodule files"));
            }
            children.insert(path.clone(), files);
        }
        submodules.insert(path.clone(), state);
    }
    let mut dirty = BTreeMap::new();
    let mut present = Vec::new();
    for path in paths {
        match fs::symlink_metadata(top.join(&path)) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                dirty.insert(path, DELETED.to_owned());
            }
            Err(error) => return Err(format!("cannot read {path}: {error}")),
            Ok(metadata) if metadata.is_dir() => {
                if submodules.contains_key(&path) {
                    return Err(format!(
                        "{path} is a submodule with content the gate does not cover"
                    ));
                }
                let tracked_symlinks = if let Some(set) = &symlinks {
                    set
                } else {
                    let parsed: BTreeSet<String> = parse_index(&index)?
                        .into_iter()
                        .filter(|entry| entry.mode == "120000")
                        .map(|entry| entry.path)
                        .collect();
                    symlinks.insert(parsed)
                };
                if tracked_symlinks.contains(&path) {
                    return Err(format!(
                        "{path} is tracked as a symlink but is a directory here"
                    ));
                }
                return Err(format!(
                    "{path} is a submodule or directory the gate does not cover"
                ));
            }
            Ok(metadata) if metadata.file_type().is_symlink() => {
                // A link to a file is digested by the file's content, as before.
                // A link to a directory has no blob, so it is digested by its
                // target text, and its files are covered as their own entries.
                match fs::canonicalize(top.join(&path)) {
                    Ok(target) if target.is_dir() => {
                        if !target.starts_with(&top) {
                            return Err(format!("{path} links outside the checkout"));
                        }
                        let text = fs::read_link(top.join(&path))
                            .map_err(|error| format!("cannot read {path}: {error}"))?;
                        dirty.insert(path, link_digest(&text));
                    }
                    _ => present.push(path),
                }
            }
            Ok(_) => present.push(path),
        }
    }
    for (path, digest) in present.iter().zip(hash_objects(git, &top, &present)?) {
        dirty.insert(path.clone(), digest);
    }
    Ok(Snapshot {
        top,
        content: Content {
            tree,
            dirty,
            submodules,
            has_submodules: true,
        },
        head_gitlinks,
        children,
    })
}

/// The canonical top level, Git directories and `HEAD^{tree}` hash of the
/// repository containing `path`, in one `git rev-parse` call. A linked
/// worktree has a different Git directory from its common directory; the
/// common directory owns the submodule module store.
fn roots_and_tree(path: &Path, git: &mut Git) -> Result<(Roots, String), String> {
    let output = git.run(
        path,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--show-toplevel",
            "--git-dir",
            "--git-common-dir",
            "--verify",
            "HEAD^{tree}",
        ],
        None,
    )?;
    let text = utf8(output)?;
    let mut lines = text.lines();
    let (Some(top), Some(git_dir), Some(common), Some(tree)) =
        (lines.next(), lines.next(), lines.next(), lines.next())
    else {
        return Err("git printed unexpected repository paths".to_owned());
    };
    if lines.next().is_some() {
        return Err("git printed unexpected repository paths".to_owned());
    }
    let tree = tree.trim().to_owned();
    if tree.is_empty() {
        return Err("git printed no tree for HEAD".to_owned());
    }
    let resolve = |name: &str| {
        fs::canonicalize(name.trim())
            .map_err(|error| format!("cannot resolve the repository ({error})"))
    };
    let top = resolve(top)?;
    let git_dir = resolve(git_dir)?;
    let common = resolve(common)?;
    Ok((
        Roots {
            linked: git_dir != common,
            top,
            common,
        },
        tree,
    ))
}

fn parse_head_gitlinks(listing: &[String]) -> Result<BTreeMap<String, String>, String> {
    let mut head = BTreeMap::new();
    for entry in listing {
        let (meta, path) = entry
            .split_once('\t')
            .ok_or_else(|| format!("unexpected git tree entry {entry:?}"))?;
        let fields: Vec<&str> = meta.split(' ').collect();
        let [mode, kind, oid] = fields.as_slice() else {
            return Err(format!("unexpected git tree entry {entry:?}"));
        };
        if *mode != GITLINK_MODE {
            continue;
        }
        if *kind != "commit" || !valid_repo_path(path) {
            return Err(format!("unexpected gitlink entry {entry:?}"));
        }
        if head.insert(path.to_owned(), (*oid).to_owned()).is_some() {
            return Err(format!("git listed {path} more than once"));
        }
    }
    Ok(head)
}

/// Every gitlink the index and `HEAD` declare, by path and committed id.
/// Each declared path must be the same regular cached entry at stage 0 in
/// both: a differing id, an extra stage, an unmerged entry, assume-unchanged,
/// skip-worktree or sparse exclusion refuses the whole checkout.
#[cfg(test)]
fn declared_gitlinks(
    index: &[String],
    listing: &[String],
) -> Result<BTreeMap<String, String>, String> {
    let head = parse_head_gitlinks(listing)?;
    declared_gitlinks_with_head(index, &head)
}

fn declared_gitlinks_with_head(
    index: &[String],
    head: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>, String> {
    let mut committed = BTreeMap::new();
    for entry in parse_index(index)? {
        if entry.mode != GITLINK_MODE {
            continue;
        }
        if entry.stage != "0" {
            return Err(format!("submodule {} is unmerged", entry.path));
        }
        if entry.flag != 'H' {
            return Err(format!(
                "submodule {} has index flags the gate does not cover",
                entry.path
            ));
        }
        if !valid_repo_path(&entry.path) {
            return Err(format!(
                "submodule {} is not a plain repository path",
                entry.path
            ));
        }
        if committed
            .insert(entry.path.clone(), entry.oid.clone())
            .is_some()
        {
            return Err(format!("git listed {} more than once", entry.path));
        }
    }
    if *head != committed {
        return Err("the index and HEAD disagree about their submodules".to_owned());
    }
    if head.len() > MAX_SUBMODULES {
        return Err(format!("more than {MAX_SUBMODULES} submodules"));
    }
    Ok(head.clone())
}

/// One index entry from `git ls-files -z -v --stage`.
struct IndexEntry {
    flag: char,
    mode: String,
    oid: String,
    stage: String,
    path: String,
}

/// Parse `git ls-files -z -v --stage` entries (`<flag> <mode> <oid>
/// <stage>\t<path>`). A malformed or unexpected field refuses.
fn parse_index(entries: &[String]) -> Result<Vec<IndexEntry>, String> {
    entries
        .iter()
        .map(|entry| {
            let (meta, path) = entry
                .split_once('\t')
                .ok_or_else(|| format!("unexpected git index entry {entry:?}"))?;
            let fields: Vec<&str> = meta.split(' ').collect();
            let [flag, mode, oid, stage] = fields.as_slice() else {
                return Err(format!("unexpected git index entry {entry:?}"));
            };
            let mut flags = flag.chars();
            let flag = flags
                .next()
                .ok_or_else(|| format!("unexpected git index entry {entry:?}"))?;
            let plausible = flags.next().is_none()
                && mode.len() == 6
                && mode.bytes().all(|byte| byte.is_ascii_digit())
                && !oid.is_empty()
                && oid.bytes().all(|byte| byte.is_ascii_hexdigit())
                && !stage.is_empty()
                && stage.bytes().all(|byte| byte.is_ascii_digit())
                && !path.is_empty();
            if !plausible {
                return Err(format!("unexpected git index entry {entry:?}"));
            }
            Ok(IndexEntry {
                flag,
                mode: (*mode).to_owned(),
                oid: (*oid).to_owned(),
                stage: (*stage).to_owned(),
                path: path.to_owned(),
            })
        })
        .collect()
}

/// A repository-relative path the gate will join to a checkout: relative,
/// without `.`/`..`, and without the separators its line protocols use.
fn valid_repo_path(path: &str) -> bool {
    !path.is_empty()
        && !path.contains('\n')
        && !path.contains('\0')
        && path
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

/// Classify one declared gitlink: `Uninitialized`, or `Exact` with this
/// checkout's prefixed tracked files. Anything else refuses.
fn classify_submodule(
    git: &mut Git,
    roots: &Roots,
    path: &str,
    expected: &str,
) -> Result<(SubmoduleState, Option<Vec<String>>), String> {
    let full = roots.top.join(path);
    let metadata = match fs::symlink_metadata(&full) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok((SubmoduleState::Uninitialized, None));
        }
        Err(error) => return Err(format!("cannot read {path}: {error}")),
        Ok(metadata) => metadata,
    };
    if metadata.file_type().is_symlink() {
        return Err(format!("{path} is a symlink, not a submodule directory"));
    }
    if !metadata.is_dir() {
        return Err(format!("{path} is not a submodule directory"));
    }
    let mut entries =
        fs::read_dir(&full).map_err(|error| format!("cannot read {path}: {error}"))?;
    match entries.next() {
        None => return Ok((SubmoduleState::Uninitialized, None)),
        Some(Err(error)) => return Err(format!("cannot read {path}: {error}")),
        Some(Ok(_)) => {}
    }
    // A linked worktree of the superproject never owns the module store, so
    // an initialized child cannot be vouched for there. Positive absence and
    // an empty directory were handled above without a child Git call.
    if roots.linked {
        return Err(format!(
            "{path} is initialized in a linked worktree, which the gate does not cover"
        ));
    }
    check_child_gitdir(roots, &full, path)?;
    let head = utf8(git.run(&full, &["rev-parse", "--verify", "HEAD"], None)?)?;
    let head = head.trim().to_owned();
    if head != expected {
        return Err(format!("{path} is at {head}, not the committed {expected}"));
    }
    // The child's own worktree root must be this directory: a `.git` pointer
    // may name any module directory under the repository, so the boundary is
    // checked rather than inferred.
    let toplevel = utf8(git.run(
        &full,
        &["rev-parse", "--path-format=absolute", "--show-toplevel"],
        None,
    )?)?;
    let toplevel = fs::canonicalize(toplevel.trim())
        .map_err(|error| format!("cannot resolve {path}'s top level: {error}"))?;
    let child =
        fs::canonicalize(&full).map_err(|error| format!("cannot resolve {path}: {error}"))?;
    if toplevel != child {
        return Err(format!("{path} is not the root of its own repository"));
    }
    let status = git.run(
        &full,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--ignore-submodules=none",
        ],
        None,
    )?;
    if !nul_separated(status)?.is_empty() {
        return Err(format!("{path} has changes the gate does not cover"));
    }
    let entries = parse_index(&nul_separated(git.run(
        &full,
        &["ls-files", "-z", "-v", "--stage"],
        None,
    )?)?)?;
    let mut files = Vec::new();
    for entry in &entries {
        if entry.flag != 'H' || entry.stage != "0" {
            return Err(format!(
                "{path}/{} has index flags the gate does not cover",
                entry.path
            ));
        }
        if entry.mode == GITLINK_MODE {
            return Err(format!(
                "{path}/{} is a nested submodule, which the gate does not cover",
                entry.path
            ));
        }
        if !is_regular_mode(&entry.mode) {
            return Err(format!(
                "{path}/{} has mode {} the gate does not cover",
                entry.path, entry.mode
            ));
        }
        if !valid_repo_path(&entry.path) {
            return Err(format!(
                "{path}/{} is not a plain repository path",
                entry.path
            ));
        }
        files.push(entry.path.clone());
    }
    if files.len() > MAX_LISTED {
        return Err(format!("{path} tracks more than {MAX_LISTED} files"));
    }
    let digests = hash_objects(git, &full, &files)?;
    let raw = raw_digest(&files, &digests);
    let prefixed = files.iter().map(|file| format!("{path}/{file}")).collect();
    Ok((SubmoduleState::Exact { head, raw }, Some(prefixed)))
}

/// The child's `.git` must point into this repository's module store under
/// the common Git directory, component-aware, with no symlink indirection.
fn check_child_gitdir(roots: &Roots, full: &Path, path: &str) -> Result<(), String> {
    let dot = full.join(".git");
    let metadata =
        fs::symlink_metadata(&dot).map_err(|error| format!("cannot read {path}/.git: {error}"))?;
    if metadata.file_type().is_symlink() {
        return Err(format!("{path}/.git is a symlink the gate does not follow"));
    }
    let target = if metadata.is_dir() {
        dot
    } else if metadata.is_file() {
        let mut bytes = Vec::new();
        fs::File::open(&dot)
            .and_then(|file| file.take(MAX_DOT_GIT_BYTES + 1).read_to_end(&mut bytes))
            .map_err(|error| format!("cannot read {path}/.git: {error}"))?;
        if bytes.len() as u64 > MAX_DOT_GIT_BYTES {
            return Err(format!("{path}/.git is larger than the gate covers"));
        }
        let text = String::from_utf8(bytes)
            .map_err(|_| format!("{path}/.git is not a UTF-8 gitdir pointer"))?;
        let line = text.trim_end_matches(['\n', '\r']);
        if line.contains(['\n', '\r']) {
            return Err(format!("{path}/.git is not a single gitdir pointer"));
        }
        let pointer = line
            .strip_prefix("gitdir: ")
            .ok_or_else(|| format!("{path}/.git is not a gitdir pointer"))?;
        let pointer = PathBuf::from(pointer.trim());
        if pointer.as_os_str().is_empty() {
            return Err(format!("{path}/.git names no gitdir"));
        }
        if pointer.is_absolute() {
            pointer
        } else {
            full.join(pointer)
        }
    } else {
        return Err(format!("{path}/.git is not a file or directory"));
    };
    let resolved = fs::canonicalize(&target)
        .map_err(|error| format!("cannot resolve {path}/.git: {error}"))?;
    let modules = module_store(&roots.common)?;
    if !resolved.starts_with(&modules) || resolved == modules {
        return Err(format!(
            "{path}/.git resolves outside this repository's module store"
        ));
    }
    Ok(())
}

/// `<common>/modules` as the trust fence. The common directory is already
/// canonical; the store itself must be a real directory, never followed
/// through a symlink, so the fence cannot be redirected outside it.
fn module_store(common: &Path) -> Result<PathBuf, String> {
    let modules = common.join("modules");
    let metadata = fs::symlink_metadata(&modules)
        .map_err(|error| format!("cannot read {}: {error}", modules.display()))?;
    if !metadata.is_dir() {
        return Err(format!(
            "{} is not a real directory the gate trusts",
            modules.display()
        ));
    }
    Ok(modules)
}

/// Modes a submodule's tracked file may have. A gitlink here is nested.
fn is_regular_mode(mode: &str) -> bool {
    matches!(mode, "100644" | "100755" | "120000")
}

/// A deterministic digest of ordered tracked paths and raw blob ids. Filters
/// and smudge normalization never enter it.
fn raw_digest(paths: &[String], digests: &[String]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"oxide-submodule-raw-v1\0");
    for (path, digest) in paths.iter().zip(digests) {
        hasher.update((path.len() as u64).to_be_bytes());
        hasher.update(path.as_bytes());
        hasher.update((digest.len() as u64).to_be_bytes());
        hasher.update(digest.as_bytes());
    }
    oxide_storage::lower_hex(&hasher.finalize())
}

/// Paths from `git status --porcelain=v1 -z --no-renames` entries.
fn status_paths(entries: &[String]) -> Result<Vec<String>, String> {
    if entries.len() > MAX_PATHS {
        return Err(format!("more than {MAX_PATHS} changed files"));
    }
    entries
        .iter()
        .map(|entry| {
            entry
                .get(3..)
                .filter(|path| entry.as_bytes().get(2) == Some(&b' ') && !path.is_empty())
                .map(str::to_owned)
                .ok_or_else(|| format!("unexpected git status entry {entry:?}"))
        })
        .collect()
}

/// A symlink to a directory's digest: SHA-256 of its target text. Git's own
/// blob digest would follow the link into the directory and fail. The `link:`
/// prefix keeps it apart from every blob digest.
fn link_digest(target: &Path) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"oxide-symlink-v1\0");
    hasher.update(target.as_os_str().as_bytes());
    format!("link:{}", oxide_storage::lower_hex(&hasher.finalize()))
}

/// Whether `path` is a symlink that resolves to a directory.
fn links_to_directory(top: &Path, path: &str) -> Result<bool, String> {
    let full = top.join(path);
    match fs::symlink_metadata(&full) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!("cannot read {path}: {error}")),
        Ok(metadata) if !metadata.file_type().is_symlink() => Ok(false),
        Ok(_) => Ok(fs::metadata(&full).is_ok_and(|target| target.is_dir())),
    }
}

/// Git blob digests of the raw file bytes, in order.
fn hash_objects(git: &mut Git, dir: &Path, paths: &[String]) -> Result<Vec<String>, String> {
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    if paths.iter().any(|path| path.contains('\n')) {
        return Err("a listed path contains a newline".to_owned());
    }
    // A leading double quote is how Git spells a C-quoted name, so a listed
    // name that starts with one is refused rather than left to Git's quoting.
    if paths.iter().any(|path| path.starts_with('"')) {
        return Err("a listed path starts with a double quote".to_owned());
    }
    let list = paths.join("\n") + "\n";
    let output = git.run(
        dir,
        &["hash-object", "--no-filters", "--stdin-paths"],
        Some(list.as_bytes()),
    )?;
    let digests: Vec<String> = utf8(output)?.lines().map(str::to_owned).collect();
    if digests.len() == paths.len() {
        Ok(digests)
    } else {
        Err("git hash-object returned the wrong number of digests".to_owned())
    }
}

/// Every path whose content may differ between two snapshots of the same
/// repository: tree entries, dirty digests and declared submodule states. Run
/// in the checkout whose object store must hold both trees.
fn differing(
    git: &mut Git,
    top: &Path,
    a: &Content,
    b: &Content,
) -> Result<BTreeSet<String>, String> {
    let mut paths = BTreeSet::new();
    if a.tree != b.tree {
        let diff = git.run(
            top,
            &[
                "diff",
                "--name-only",
                "-z",
                "--no-renames",
                &a.tree,
                &b.tree,
            ],
            None,
        )?;
        paths.extend(nul_separated(diff)?);
    }
    paths.extend(dirty_differences(a, b));
    paths.extend(submodule_differences(a, b));
    Ok(paths)
}

/// A path dirty on either side differs unless both carry the same digest.
fn dirty_differences(a: &Content, b: &Content) -> BTreeSet<String> {
    a.dirty
        .keys()
        .chain(b.dirty.keys())
        .filter(|path| a.dirty.get(*path) != b.dirty.get(*path))
        .cloned()
        .collect()
}

/// A declared submodule differs unless both sides classify it identically: an
/// uninitialized and an initialized worktree at the same gitlink still differ.
fn submodule_differences(a: &Content, b: &Content) -> BTreeSet<String> {
    a.submodules
        .keys()
        .chain(b.submodules.keys())
        .filter(|path| a.submodules.get(*path) != b.submodules.get(*path))
        .cloned()
        .collect()
}

/// Set mtime to now on each listed checkout file that is not newer than the
/// anchor. Missing files are skipped: Cargo rebuilds a unit whose input is
/// gone. A symlink is followed only inside the checkout, and one to a
/// directory is skipped: the files it reaches are listed inputs of their own.
/// A directory is skipped only when this snapshot classified it as a declared
/// submodule; any other directory still refuses, and no gitlink directory is
/// ever touched.
fn refresh<'a>(
    top: &Path,
    paths: impl IntoIterator<Item = &'a String>,
    anchor_ns: u64,
    submodules: &BTreeMap<String, SubmoduleState>,
) -> Result<usize, String> {
    let mut refreshed = 0;
    for path in paths {
        if submodules.contains_key(path) {
            continue;
        }
        let full = top.join(path);
        let target = match fs::symlink_metadata(&full) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(format!("cannot read {path}: {error}")),
            Ok(metadata) if metadata.file_type().is_symlink() => match fs::canonicalize(&full) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(format!("cannot resolve {path}: {error}")),
                Ok(target) if !target.starts_with(top) => {
                    return Err(format!("{path} links outside the checkout"));
                }
                // The files a directory link reaches are listed inputs of their
                // own, refreshed as their own paths by the caller.
                Ok(target) if target.is_dir() => continue,
                Ok(target) => target,
            },
            Ok(_) => full,
        };
        let metadata =
            fs::metadata(&target).map_err(|error| format!("cannot read {path}: {error}"))?;
        if metadata.is_dir() {
            return Err(format!(
                "{path} is a submodule or directory the gate does not cover"
            ));
        }
        if mtime_ns(&metadata) <= anchor_ns {
            touch(&target)?;
            refreshed += 1;
        }
    }
    Ok(refreshed)
}

fn mtime_ns(metadata: &fs::Metadata) -> u64 {
    let seconds = u64::try_from(metadata.mtime()).unwrap_or(0);
    let nanos = u64::try_from(metadata.mtime_nsec()).unwrap_or(0);
    seconds.saturating_mul(1_000_000_000).saturating_add(nanos)
}

/// mtime to now, access time unchanged, contents untouched.
#[allow(unsafe_code, reason = "Calls libc utimensat")]
fn touch(path: &Path) -> Result<(), String> {
    let name = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| format!("{} contains a NUL byte", path.display()))?;
    let times = [
        libc::timespec {
            tv_sec: 0,
            tv_nsec: libc::UTIME_OMIT,
        },
        libc::timespec {
            tv_sec: 0,
            tv_nsec: libc::UTIME_NOW,
        },
    ];
    // SAFETY: `name` is NUL-terminated and `times` holds two valid entries.
    if unsafe { libc::utimensat(libc::AT_FDCWD, name.as_ptr(), times.as_ptr(), 0) } == 0 {
        Ok(())
    } else {
        Err(format!(
            "cannot refresh {}: {}",
            path.display(),
            std::io::Error::last_os_error()
        ))
    }
}

/// Files to refresh for a cross-checkout slot reuse: the intersection of
/// today's candidate set (Git-listed owned files, differing paths, origin
/// uncertain paths, and changed submodule files) with the actual Cargo input
/// set read from the slot's compiled unit fingerprints and dep-info. Files
/// outside Cargo's input set are never touched. If the slot's inputs cannot
/// be established with confidence, returns an error so the slot is not shared.
fn cross_checkout_files(
    git: &mut Git,
    snapshot: &Snapshot,
    checkout: &Path,
    build_dir: &Path,
    origin: &Origin,
    changed: &BTreeSet<String>,
    metadata: &serde_json::Value,
) -> Result<(usize, Vec<String>), String> {
    let top = &snapshot.top;
    let graph = resolve_graph(metadata)?;
    let canonical = |paths: &[PathBuf]| {
        paths
            .iter()
            .map(|path| {
                fs::canonicalize(path)
                    .map_err(|error| format!("cannot resolve {}: {error}", path.display()))
            })
            .collect::<Result<Vec<_>, _>>()
    };
    let local_manifests: Vec<PathBuf> = graph.local.iter().map(|(_, path)| path.clone()).collect();
    let foreign_manifests: Vec<PathBuf> =
        graph.foreign.iter().map(|(_, path)| path.clone()).collect();
    let canonical_local = canonical(&local_manifests)?;
    let canonical_foreign = canonical(&foreign_manifests)?;
    let local = package_dirs(top, &canonical_local)?;
    let foreign = package_dirs(top, &canonical_foreign)?;
    if let Some(dir) = local.intersection(&foreign).next() {
        return Err(format!("two packages claim {dir:?}"));
    }
    let targets = contained(top, &canonical(&graph.targets)?)?;
    let mut listed = nul_separated(git.run(
        top,
        &[
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ],
        None,
    )?)?;
    // An initialized submodule's tracked sources are local inputs too. Its
    // ignored files stay out, as before.
    for files in snapshot.children.values() {
        listed.extend(files.iter().cloned());
    }
    if listed.len() > MAX_LISTED {
        return Err(format!("more than {MAX_LISTED} repository files"));
    }
    let owned = owned_files(&local, &foreign, &targets, &listed)?;

    let mut local_in_checkout = BTreeMap::new();
    let mut known_external = BTreeSet::new();
    for ((name, _), manifest) in graph.local.iter().zip(&canonical_local) {
        let dir = manifest
            .parent()
            .ok_or_else(|| format!("{} has no directory", manifest.display()))?;
        if let Ok(rel) = dir.strip_prefix(top) {
            let rel = rel
                .to_str()
                .ok_or_else(|| format!("{} is not UTF-8", dir.display()))?;
            if local_in_checkout
                .insert(name.clone(), rel.to_owned())
                .is_some()
            {
                return Err(format!("two local packages share the name `{name}`"));
            }
        } else {
            known_external.insert(name.clone());
        }
    }
    for (name, _) in &graph.foreign {
        known_external.insert(name.clone());
    }
    // The command's features may leave a registry or Git package inactive that
    // the slot's build activated (`--all-features`). The lock records them all.
    let workspace_root = metadata
        .get("workspace_root")
        .and_then(serde_json::Value::as_str)
        .ok_or("Cargo metadata has no workspace root")?;
    known_external.extend(slot_inputs::lockfile_external_packages(
        &Path::new(workspace_root).join("Cargo.lock"),
    )?);

    let package_map = slot_inputs::PackageMap {
        local_in_checkout,
        known_external,
        local_dirs: local.clone(),
        foreign_dirs: foreign.clone(),
    };
    let inputs = slot_inputs::collect_slot_inputs(
        build_dir,
        &origin.checkout,
        checkout,
        top,
        &package_map,
        &owned,
    )?;

    let mut candidates: BTreeSet<String> = owned.into_iter().collect();
    candidates.extend(changed.iter().cloned());
    candidates.extend(origin.uncertain.iter().cloned());
    for path in changed {
        if let Some(SubmoduleState::Exact { .. }) = snapshot.content.submodules.get(path) {
            if let Some(files) = snapshot.children.get(path) {
                candidates.extend(files.iter().cloned());
            }
        }
    }
    let foreign_owned =
        |path: &str| deepest_owner(&local, &foreign, path).is_some_and(|dir| foreign.contains(dir));
    let files: Vec<String> = inputs
        .into_iter()
        .filter(|path| candidates.contains(path) && !foreign_owned(path))
        .collect();

    // A followed symlink must not reach a registry or Git package's file.
    // `git ls-files --cached` still lists tracked files deleted in the working
    // tree; skip absent paths and dangling symlinks here, matching `refresh`,
    // while keeping refusals for unreadable entries.
    for path in &files {
        let full = top.join(path);
        let is_link = match fs::symlink_metadata(&full) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(format!("cannot read {path}: {error}")),
            Ok(metadata) => metadata.file_type().is_symlink(),
        };
        if !is_link {
            continue;
        }
        let target = match fs::canonicalize(&full) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(format!("cannot resolve {path}: {error}")),
            Ok(target) => target,
        };
        for relative in contained(top, &[target])? {
            if deepest_owner(&local, &foreign, &relative).is_some_and(|dir| foreign.contains(dir)) {
                return Err(format!("{path} links into a registry or Git package"));
            }
        }
    }
    Ok((local.len(), files))
}

/// A Cargo call in the guarded command's context: the same Cargo, working
/// directory (so the same config files) and inherited environment, plus
/// `args` and the workspace manifest.
fn cargo_command(checkout: &Path, leading: &[&str], args: &[OsString]) -> Command {
    let mut command = Command::new(crate::CARGO);
    command
        .args(leading)
        .args(args)
        .arg("--manifest-path")
        .arg(checkout.join("Cargo.toml"));
    crate::wrapper::apply(&mut command);
    command
}

/// The gate's metadata arguments: the guarded command's own, plus
/// `--offline` and `--locked` where it lacks them. Metadata then never
/// downloads a package or writes the lock file, whatever the request.
fn probe_args(request: &Resolution) -> Vec<OsString> {
    let mut args = request.args.clone();
    if !request.offline() {
        args.push(OsString::from("--offline"));
    }
    if !request.locked() {
        args.push(OsString::from("--locked"));
    }
    args
}

/// Successful metadata can outlive a slot refusal, but only inside this
/// command. Observe inputs before the probe so changes during the call also
/// invalidate its result on the next attempt.
#[derive(Default)]
pub struct MetadataProbe {
    previous: Option<MetadataRead>,
    #[cfg(test)]
    cargo_home: Option<PathBuf>,
}

struct MetadataRead {
    inputs: Option<metadata_inputs::Inputs>,
    value: serde_json::Value,
}

impl MetadataProbe {
    fn read(
        &mut self,
        checkout: &Path,
        request: &Resolution,
        wait: &mut CacheWait,
        cargo_version: &str,
    ) -> Result<&serde_json::Value, Refusal> {
        let inputs = metadata_inputs::Inputs::observe(checkout, request, cargo_version);
        let result = if let Some(previous) = self
            .previous
            .take()
            .filter(|previous| inputs.is_some() && previous.inputs == inputs)
        {
            previous
        } else {
            let value = cargo_metadata(checkout, request, wait, self.cargo_home())?;
            let inputs = inputs.filter(|inputs| inputs.covers(checkout, &value));
            MetadataRead { inputs, value }
        };
        Ok(&self.previous.insert(result).value)
    }

    fn cargo_home(&self) -> Option<&Path> {
        #[cfg(test)]
        {
            self.cargo_home.as_deref()
        }
        #[cfg(not(test))]
        {
            None
        }
    }

    #[cfg(test)]
    fn with_cargo_home(cargo_home: &Path) -> Self {
        Self {
            previous: None,
            cargo_home: Some(cargo_home.to_owned()),
        }
    }
}

/// The workspace graph from `cargo metadata`. The call itself has no
/// effects. When Cargo refuses because the lock file is missing or stale:
/// - a help request resolves nothing, so the slot is only refused;
/// - a `--locked` or `--frozen` command fails under plain Cargo when the
///   lock is missing, or when it is offline in any case: the refusal is the
///   command's own and ends it;
/// - a command allowed to write a missing lock gets it from `cargo
///   generate-lockfile` with its own arguments: Cargo's resolution with no
///   previous lock, as its build would do; no package is downloaded;
/// - anything else refuses the slot, and the cold build does Cargo's own
///   lock work.
///
/// Ending the command or writing its lock acts for Cargo, so both need a
/// built-in Cargo build command whose arguments Cargo accepts. External and
/// unknown commands, and arguments Cargo rejects, never resolve under plain
/// Cargo: they only refuse the slot, and Cargo then runs them as usual.
fn cargo_metadata(
    checkout: &Path,
    request: &Resolution,
    wait: &mut CacheWait,
    cargo_home: Option<&Path>,
) -> Result<serde_json::Value, Refusal> {
    let refused = match probe(checkout, request, wait, cargo_home)? {
        Ok(metadata) => return Ok(metadata),
        Err(refused) => refused,
    };
    let missing = !request.moves_lockfile() && !checkout.join("Cargo.lock").exists();
    let reason =
        |message: &str| -> Refusal { format!("cargo metadata failed: {}", message.trim()).into() };
    let (terminal, check) = match lock_step(request, missing) {
        LockStep::Refuse(None) => return Err(reason(&refused.message)),
        LockStep::Refuse(Some(why)) => return Err(Refusal::Unvouched(why.to_owned())),
        LockStep::End(check) => (true, check),
        LockStep::Generate(check) => (false, check),
    };
    let mut parse = Command::new(crate::CARGO);
    parse.args(check);
    crate::wrapper::apply(&mut parse);
    if let Some(cargo_home) = cargo_home {
        parse.env("CARGO_HOME", cargo_home);
    }
    if !cargo_accepts(parse)? {
        return Err(Refusal::Unvouched(
            "Cargo rejects this command's arguments, so it never resolves the lock file".to_owned(),
        ));
    }
    if terminal {
        return Err(Refusal::Lock {
            code: refused.code,
            message: refused.message,
        });
    }
    let mut command = cargo_command(checkout, &["generate-lockfile"], &request.args);
    if let Some(cargo_home) = cargo_home {
        command.env("CARGO_HOME", cargo_home);
    }
    let generated = run_cargo(command, MAX_METADATA_ERROR_BYTES)?;
    if !generated.status.success() {
        return Err(format!(
            "cargo generate-lockfile failed: {}",
            generated.stderr.trim()
        )
        .into());
    }
    probe(checkout, request, wait, cargo_home)?.map_err(|refused| reason(&refused.message))
}

/// What the gate does about Cargo's lock refusal, before the parse check.
#[derive(Debug, Eq, PartialEq)]
enum LockStep<'a> {
    /// Refuse the slot, with this reason or Cargo's own message.
    Refuse(Option<&'static str>),
    /// End the command with Cargo's refusal if Cargo accepts these arguments.
    End(&'a [OsString]),
    /// Write the missing lock if Cargo accepts these arguments.
    Generate(&'a [OsString]),
}

fn lock_step(request: &Resolution, missing: bool) -> LockStep<'_> {
    if request.help {
        return LockStep::Refuse(None);
    }
    let terminal = request.locked() && (missing || request.offline());
    if request.locked() && !terminal {
        return LockStep::Refuse(None);
    }
    if !request.locked() && !missing {
        return LockStep::Refuse(Some(
            "the lock file needs updating; this command's Cargo updates it",
        ));
    }
    match &request.parse_check {
        None => LockStep::Refuse(Some(
            "only a built-in Cargo build command resolves the lock file",
        )),
        Some(check) if terminal => LockStep::End(check),
        Some(check) => LockStep::Generate(check),
    }
}

/// Run the parse check (`Resolution::parse_check`): Cargo accepts the
/// arguments when its first error is the refusal of the unknown `-Z`.
/// The call sets `CARGO_TERM_COLOR=never` and removes `CLICOLOR_FORCE`, so
/// Cargo's first error line stays the uncoloured `error:` the match uses.
/// An environment value overrides `term.color` in config.
fn cargo_accepts(mut command: Command) -> Result<bool, String> {
    command
        .env("CARGO_TERM_COLOR", "never")
        .env_remove("CLICOLOR_FORCE");
    let output = run_cargo(command, MAX_METADATA_ERROR_BYTES)?;
    let first_error = output
        .stderr
        .lines()
        .find(|line| line.starts_with("error:"));
    Ok(output.status.code() == Some(101)
        && first_error.is_some_and(|line| line.contains("`-Z` flag")))
}

/// Cargo's refusal to create or update the lock file.
struct LockRefused {
    code: u8,
    message: String,
}

/// One effect-free metadata call. `Ok(Err(_))` is Cargo's lock refusal.
///
/// Time spent waiting for Cargo's package-cache lock does not count against
/// `METADATA_TIME`: it counts towards the command's own [`CacheWait`], whose
/// limits end it, with a signal still interrupting it. The work allowance
/// starts at the first look that finds Cargo clear of the lock; each observed
/// wait pauses it.
fn probe(
    checkout: &Path,
    request: &Resolution,
    wait: &mut CacheWait,
    cargo_home: Option<&Path>,
) -> Result<Result<serde_json::Value, LockRefused>, Refusal> {
    let mut command = cargo_command(
        checkout,
        &["metadata", "--format-version", "1"],
        &probe_args(request),
    );
    if let Some(cargo_home) = cargo_home {
        command.env("CARGO_HOME", cargo_home);
    }
    let lock = cargo_lock::home_of(&command).map(|home| cargo_lock::package_cache(&home));
    let timeout = crate::budget::clamp(METADATA_TIME);
    let output = run_cargo_bounded(
        command,
        MAX_METADATA_BYTES,
        timeout,
        lock.as_deref().map(|path| LockWait {
            path,
            wait,
            look: cargo_lock::look,
        }),
    );
    let output = match output {
        Ok(output) => output,
        Err(error) => return Err(call_refusal(&error, lock.as_deref(), wait)),
    };
    if !output.status.success() {
        if output.status.code().is_some() && output.stderr.contains(LOCK_REFUSAL) {
            return Ok(Err(LockRefused {
                code: crate::process::exit_code(output.status),
                message: output.stderr,
            }));
        }
        return Err(format!("cargo metadata failed: {}", output.stderr.trim()).into());
    }
    if output.overflow {
        return Err("cargo metadata output exceeds the gate's limit".into());
    }
    serde_json::from_slice(&output.stdout)
        .map(Ok)
        .map_err(|error| format!("Cargo metadata is not JSON: {error}").into())
}

/// What a failed probe means for the slot. A wait that reached its limit
/// while another process still holds the package-cache lock is that lock's
/// refusal. Any other failure keeps its ordinary reason.
fn call_refusal(error: &CallError, lock: Option<&Path>, wait: &CacheWait) -> Refusal {
    let now = Instant::now();
    let report = match error {
        CallError::ReturnSlot => return Refusal::ReturnSlot,
        CallError::LockWait(expiry) => lock.and_then(|lock| {
            cargo_lock::blocked_report(lock, wait.waited(now), &wait.reason(*expiry, now))
        }),
        CallError::TimedOut | CallError::Failed(_) => None,
    };
    match report {
        Some(report) => Refusal::CacheLock(report),
        None => Refusal::Unvouched(error.to_string()),
    }
}

/// Why a bounded Cargo call gave no output.
#[derive(Debug)]
enum CallError {
    /// The call outlived its work clock.
    TimedOut,
    /// The command's package-cache lock wait reached this limit.
    LockWait(Expiry),
    /// The call waits behind a long holder; see [`Refusal::ReturnSlot`].
    ReturnSlot,
    Failed(String),
}

impl std::fmt::Display for CallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TimedOut => f.write_str("Cargo did not finish in time"),
            Self::LockWait(_) => f.write_str("Cargo waited too long for its package-cache lock"),
            Self::ReturnSlot => f.write_str("Cargo is waiting for its package-cache lock"),
            Self::Failed(reason) => f.write_str(reason),
        }
    }
}

pub(crate) struct CargoOutput {
    pub(crate) status: std::process::ExitStatus,
    pub(crate) stdout: Vec<u8>,
    pub(crate) overflow: bool,
    pub(crate) stderr: String,
}

/// Run one Cargo call, bounded in output and lifetime.
pub(crate) fn run_cargo(command: Command, stdout_cap: u64) -> Result<CargoOutput, String> {
    run_cargo_bounded(
        command,
        stdout_cap,
        crate::budget::clamp(METADATA_TIME),
        None,
    )
    .map_err(|error| error.to_string())
}

/// How often a lock-aware call asks whether its child waits on the lock.
/// The classification runs `lsof`, so it stays well clear of the exit poll.
const LOCK_POLL: Duration = Duration::from_millis(200);
/// After the child exits, how long its pipes may still take to settle when
/// no work deadline is left to draw on.
const DRAIN_SETTLE: Duration = Duration::from_secs(2);

/// The time a call may spend on its own work. It starts at the first look that
/// finds the child clear of the lock (startup before that look is charged to
/// it), pauses while a wait lasts, and never runs past `cap`, the command's
/// admission deadline. The waiting itself is [`CacheWait`]'s.
struct WorkClock {
    allowance: Duration,
    cap: Option<Instant>,
    deadline: Option<Instant>,
    paused_since: Option<Instant>,
}

impl WorkClock {
    fn new(allowance: Duration, cap: Option<Instant>) -> Self {
        Self {
            allowance,
            cap,
            deadline: None,
            paused_since: None,
        }
    }

    fn pause(&mut self, now: Instant) {
        self.paused_since.get_or_insert(now);
    }

    fn run(&mut self, now: Instant) {
        let paused = self
            .paused_since
            .take()
            .map_or(Duration::ZERO, |since| now.duration_since(since));
        let deadline = self
            .deadline
            .map_or(now + self.allowance, |deadline| deadline + paused);
        self.deadline = Some(self.cap.map_or(deadline, |cap| deadline.min(cap)));
    }

    /// The end of the running clock; `None` while it is paused.
    fn deadline(&self) -> Option<Instant> {
        self.deadline.filter(|_| self.paused_since.is_none())
    }

    fn expired(&self, now: Instant) -> bool {
        self.deadline().is_some_and(|deadline| now >= deadline)
    }
}

/// The package-cache lock a call may wait on, and its command's wait so far.
struct LockWait<'a> {
    path: &'a Path,
    wait: &'a mut CacheWait,
    look: fn(i32, &Path) -> cargo_lock::Look,
}

impl LockWait<'_> {
    /// Look at the child's lock state and apply it to both clocks. An error
    /// ends the call.
    fn step(&mut self, group: i32, clock: &mut WorkClock) -> Result<(), CallError> {
        use cargo_lock::Look;

        let look = (self.look)(group, self.path);
        let now = Instant::now();
        let holders = match &look {
            Look::Waiting(holders) => holders,
            // The child may be blocked, so this is a wait without progress
            // and never spends the work allowance.
            Look::Blind => &BTreeSet::new(),
            Look::Clear | Look::Unopened => {
                if look == Look::Clear {
                    self.wait.clear(now);
                } else {
                    self.wait.pause(now);
                }
                clock.run(now);
                return Ok(());
            }
        };
        clock.pause(now);
        self.wait.waiting(holders, now);
        if let Some(expiry) = self.wait.expired(now) {
            return Err(CallError::LockWait(expiry));
        }
        // Give the slot back only for a wait that was seen: a blind look may
        // be the child holding the lock itself. A shared holder does not stop
        // the wait before leasing, so returning the slot would gain nothing.
        if look != Look::Blind
            && self.wait.should_return_slot(now)
            && cargo_lock::exclusively_held(self.path)
        {
            self.wait.return_slot(now);
            return Err(CallError::ReturnSlot);
        }
        Ok(())
    }
}

/// Run one Cargo call under an explicit work allowance. With `lock`, the
/// call's process group is watched while it runs: a wait on that lock is named
/// as it happens and counts towards the command's [`CacheWait`] instead of
/// `timeout`.
fn run_cargo_bounded(
    mut command: Command,
    stdout_cap: u64,
    timeout: Duration,
    mut lock: Option<LockWait<'_>>,
) -> Result<CargoOutput, CallError> {
    use std::os::unix::process::CommandExt;
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // Its own group, so a timeout can stop everything Cargo started and
        // not only the leader that inherited the pipes.
        .process_group(0)
        .spawn()
        .map_err(|error| CallError::Failed(format!("could not start Cargo: {error}")))?;
    let group = i32::try_from(child.id()).ok();
    let _watch = lock.as_ref().zip(group).map(|(lock, group)| {
        cargo_lock::Watch::start(
            group,
            lock.path.to_path_buf(),
            "the freshness check",
            lock.wait.waited(Instant::now()),
        )
    });
    let uncaptured = |what: &str| CallError::Failed(format!("Cargo {what} was not captured"));
    let stdout = child.stdout.take().ok_or_else(|| uncaptured("stdout"))?;
    let stderr = child.stderr.take().ok_or_else(|| uncaptured("stderr"))?;
    // Readers settle through a channel so a descendant that keeps a pipe open
    // cannot make this function join forever after a timed kill.
    let (out_sender, out_receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = out_sender.send(read_capped(stdout, stdout_cap));
    });
    let (err_sender, err_receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = err_sender.send(read_capped(stderr, MAX_METADATA_ERROR_BYTES));
    });
    // One work deadline covers the exit wait and both pipe drains, and the
    // drains get no second full bound after the child exits. Without a lock
    // it runs from the start; with one it runs only while the child is clear
    // of the lock, so a long wait for other Cargo work never spends it.
    let cap = lock.as_ref().and_then(|lock| lock.wait.deadline());
    let mut clock = WorkClock::new(timeout, cap);
    if lock.is_none() {
        clock.run(Instant::now());
    }
    let mut next_lock_poll = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) => {
                let now = Instant::now();
                if let (Some(lock), Some(group)) = (lock.as_mut(), group) {
                    if now >= next_lock_poll {
                        next_lock_poll = now + LOCK_POLL;
                        if let Err(error) = lock.step(group, &mut clock) {
                            break Err(error);
                        }
                    }
                    if crate::process::received_signal().is_some() {
                        break Err(CallError::Failed(
                            "Cargo was stopped by a signal".to_owned(),
                        ));
                    }
                    if clock.deadline().is_none() && lock.wait.past_deadline(now) {
                        break Err(CallError::LockWait(Expiry::Deadline));
                    }
                }
                if clock.expired(now) {
                    break Err(CallError::TimedOut);
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => {
                break Err(CallError::Failed(format!(
                    "could not wait for Cargo: {error}"
                )))
            }
        }
    };
    let status = match status {
        Ok(status) => status,
        Err(error) => {
            // Our own child and the group it led: a bounded KILL and reap
            // closes its pipes unless something it started still holds them.
            // Those readers are detached.
            crate::describe::stop_group_and_reap(&mut child);
            return Err(error);
        }
    };
    if let Some(lock) = lock.as_mut().filter(|_| clock.deadline().is_none()) {
        // The child was last seen waiting and has since finished.
        lock.wait.clear(Instant::now());
    }
    // A child that exits while the last look still found it waiting leaves
    // no deadline to draw the drains from; give them one short settle bound
    // instead of a fresh full allowance.
    let drain_deadline = clock
        .deadline()
        .unwrap_or_else(|| Instant::now() + DRAIN_SETTLE);
    let mut drain = |receiver: &mpsc::Receiver<std::io::Result<(Vec<u8>, bool)>>, what: &str| {
        let left = drain_deadline.saturating_duration_since(Instant::now());
        receiver.recv_timeout(left).map_err(|_| {
            crate::describe::stop_group_and_reap(&mut child);
            CallError::Failed(format!("{what} did not finish in time"))
        })
    };
    let (stdout, overflow) = drain(&out_receiver, "Cargo output")?
        .map_err(|error| CallError::Failed(format!("cannot read Cargo output: {error}")))?;
    let stderr = drain(&err_receiver, "Cargo error output")?.map_or_default(|(bytes, _)| bytes);
    Ok(CargoOutput {
        status,
        stdout,
        overflow,
        stderr: String::from_utf8_lossy(&stderr).into_owned(),
    })
}

/// Up to `cap` bytes, then drain the rest so the writer never blocks.
/// `true` when the stream was longer.
fn read_capped(reader: impl Read, cap: u64) -> std::io::Result<(Vec<u8>, bool)> {
    let mut reader = reader;
    let mut bytes = Vec::new();
    (&mut reader).take(cap).read_to_end(&mut bytes)?;
    let rest = std::io::copy(&mut reader, &mut std::io::sink())?;
    Ok((bytes, rest > 0))
}

/// Package manifests and local target sources from `cargo metadata`.
#[derive(Debug, Default)]
struct Graph {
    /// Packages with no registry or Git source: `(name, manifest_path)`.
    local: Vec<(String, PathBuf)>,
    /// Registry and Git packages: `(name, manifest_path)`.
    foreign: Vec<(String, PathBuf)>,
    /// Every target source of a local package, build scripts included.
    targets: Vec<PathBuf>,
}

/// Split Cargo's resolved packages by source. A package whose name, source,
/// manifest or targets cannot be read is refused.
fn resolve_graph(metadata: &serde_json::Value) -> Result<Graph, String> {
    let packages = metadata
        .get("packages")
        .and_then(serde_json::Value::as_array)
        .ok_or("Cargo metadata lists no packages")?;
    let mut graph = Graph::default();
    for package in packages {
        let name = package
            .get("name")
            .and_then(serde_json::Value::as_str)
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .ok_or("Cargo metadata has a package without a name")?;
        let manifest = package
            .get("manifest_path")
            .and_then(serde_json::Value::as_str)
            .map(PathBuf::from)
            .ok_or("Cargo metadata has a package without a manifest path")?;
        match package.get("source") {
            Some(serde_json::Value::String(_)) => {
                graph.foreign.push((name, manifest));
                continue;
            }
            Some(serde_json::Value::Null) => graph.local.push((name, manifest)),
            _ => return Err("Cargo metadata has a package with an unreadable source".to_owned()),
        }
        let targets = package
            .get("targets")
            .and_then(serde_json::Value::as_array)
            .ok_or("Cargo metadata has a local package without targets")?;
        for target in targets {
            let source = target
                .get("src_path")
                .and_then(serde_json::Value::as_str)
                .ok_or("Cargo metadata has a local target without a source path")?;
            graph.targets.push(PathBuf::from(source));
        }
    }
    Ok(graph)
}

/// Directories, relative to `top`, of the canonical manifests under it.
/// Component-aware: `/repo-other` is not under `/repo`. Two packages in one
/// directory are refused as ambiguous.
fn package_dirs(top: &Path, manifests: &[PathBuf]) -> Result<BTreeSet<String>, String> {
    let mut dirs = BTreeSet::new();
    for manifest in manifests {
        let dir = manifest
            .parent()
            .ok_or_else(|| format!("{} has no directory", manifest.display()))?;
        for relative in contained(top, &[dir.to_path_buf()])? {
            if !dirs.insert(relative) {
                return Err(format!("two packages claim {}", dir.display()));
            }
        }
    }
    Ok(dirs)
}

/// The canonical paths under `top`, relative to it; others are dropped.
fn contained(top: &Path, paths: &[PathBuf]) -> Result<BTreeSet<String>, String> {
    let mut inside = BTreeSet::new();
    for path in paths {
        let Ok(relative) = path.strip_prefix(top) else {
            continue;
        };
        let relative = relative
            .to_str()
            .ok_or_else(|| format!("{} is not UTF-8", path.display()))?;
        inside.insert(relative.to_owned());
    }
    Ok(inside)
}

/// Listed files whose deepest package directory is not a registry or Git
/// package's. A local target inside such a package is ambiguous and refused. Each local manifest and target
/// source must be listed: a file Git cannot see would be silently skipped.
fn owned_files(
    local: &BTreeSet<String>,
    foreign: &BTreeSet<String>,
    targets: &BTreeSet<String>,
    listed: &[String],
) -> Result<Vec<String>, String> {
    let visible: BTreeSet<&str> = listed.iter().map(String::as_str).collect();
    let manifests = local.iter().map(|dir| {
        Path::new(dir)
            .join("Cargo.toml")
            .to_str()
            .map(str::to_owned)
    });
    for required in manifests.chain(targets.iter().cloned().map(Some)) {
        match required {
            Some(path) if visible.contains(path.as_str()) => {}
            Some(path) => {
                return Err(format!(
                    "{path} is not visible to Git; the gate cannot cover its package"
                ))
            }
            None => return Err("a package path is not UTF-8".to_owned()),
        }
    }
    let foreign_owned =
        |path: &str| deepest_owner(local, foreign, path).is_some_and(|dir| foreign.contains(dir));
    if let Some(target) = targets.iter().find(|target| foreign_owned(target)) {
        return Err(format!(
            "local target {target} lies in a registry or Git package"
        ));
    }
    Ok(listed
        .iter()
        .filter(|path| !foreign_owned(path))
        .cloned()
        .collect())
}

/// The deepest local or foreign package directory containing `path`.
fn deepest_owner<'a>(
    local: &'a BTreeSet<String>,
    foreign: &'a BTreeSet<String>,
    path: &str,
) -> Option<&'a String> {
    local
        .iter()
        .chain(foreign)
        .filter(|dir| Path::new(path).starts_with(dir))
        .max_by_key(|dir| Path::new(dir).components().count())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The gate for a command that has not waited for the package cache.
    fn prepare(
        checkout: &Path,
        build_dir: &Path,
        prior: &Prior,
        request: &Resolution,
    ) -> Result<Gate, Refusal> {
        super::prepare(
            checkout,
            build_dir,
            prior,
            request,
            &mut CacheWait::new(None),
            &mut MetadataProbe::default(),
        )
    }

    fn prepare_with_cargo_home(
        checkout: &Path,
        build_dir: &Path,
        prior: &Prior,
        request: &Resolution,
        cargo_home: &Path,
    ) -> Result<Gate, Refusal> {
        super::prepare(
            checkout,
            build_dir,
            prior,
            request,
            &mut CacheWait::new(None),
            &mut MetadataProbe::with_cargo_home(cargo_home),
        )
    }

    fn content(tree: &str, dirty: &[(&str, &str)]) -> Content {
        Content {
            tree: tree.to_owned(),
            dirty: dirty
                .iter()
                .map(|(path, digest)| ((*path).to_owned(), (*digest).to_owned()))
                .collect(),
            submodules: BTreeMap::new(),
            has_submodules: true,
        }
    }

    fn origin_with(version: u32, content: Content) -> Origin {
        Origin {
            checkout: PathBuf::from("/a"),
            content,
            content_version: version,
            anchor_ns: 0,
            uncertain: BTreeSet::new(),
        }
    }

    #[test]
    fn dirty_paths_differ_unless_both_sides_match() {
        let a = content(
            "t",
            &[("src/a.rs", "1"), ("same.rs", "9"), ("gone.rs", DELETED)],
        );
        let b = content("t", &[("src/a.rs", "2"), ("same.rs", "9"), ("new.rs", "3")]);
        let paths: Vec<String> = dirty_differences(&a, &b).into_iter().collect();
        assert_eq!(paths, ["gone.rs", "new.rs", "src/a.rs"]);
        assert!(dirty_differences(&a, &a).is_empty());
    }

    #[test]
    fn status_entries_yield_repository_paths() {
        let entries = [" M src/lib.rs", "?? data/new file.txt", "D  old.rs"].map(str::to_owned);
        assert_eq!(
            status_paths(&entries).expect("parses"),
            ["src/lib.rs", "data/new file.txt", "old.rs"]
        );
        assert!(status_paths(&["XYZ".to_owned()]).is_err());
        assert!(status_paths(&vec![" M a".to_owned(); MAX_PATHS + 1]).is_err());
    }

    fn set(items: &[&str]) -> BTreeSet<String> {
        items.iter().map(|item| (*item).to_owned()).collect()
    }

    #[test]
    fn metadata_runs_in_the_guarded_context_and_never_writes_or_downloads() {
        let request = |values: &[&str]| Resolution {
            args: values.iter().map(OsString::from).collect(),
            help: false,
            parse_check: None,
        };
        let probe = |values: &[&str]| -> Vec<String> {
            probe_args(&request(values))
                .into_iter()
                .map(|value| value.into_string().expect("UTF-8"))
                .collect()
        };
        assert_eq!(probe(&[]), ["--offline", "--locked"]);
        assert_eq!(probe(&["--locked"]), ["--locked", "--offline"]);
        assert_eq!(probe(&["--offline"]), ["--offline", "--locked"]);
        assert_eq!(
            probe(&["--frozen", "--config", "net.offline=false"]),
            ["--frozen", "--config", "net.offline=false"]
        );
        assert_eq!(
            probe(&["--config=net.offline=true", "-Zx"]),
            ["--config=net.offline=true", "-Zx", "--offline", "--locked"]
        );
        let command = cargo_command(
            Path::new("/w"),
            &["metadata", "--format-version", "1"],
            &probe_args(&request(&["--config", "net.offline=false"])),
        );
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            [
                "metadata",
                "--format-version",
                "1",
                "--config",
                "net.offline=false",
                "--offline",
                "--locked",
                "--manifest-path",
                "/w/Cargo.toml",
            ]
        );
        // Same working directory and environment as the guarded command:
        // Cargo resolves config files, `CARGO_NET_OFFLINE` and precedence.
        // The only addition is the guarded command's own wrapper policy.
        assert_eq!(command.get_current_dir(), None);
        let envs: Vec<_> = command.get_envs().collect();
        if crate::wrapper::Policy::from_env() == crate::wrapper::Policy::Keep {
            assert!(envs.is_empty(), "{envs:?}");
        } else {
            assert_eq!(
                envs,
                [(
                    std::ffi::OsStr::new("RUSTC_WRAPPER"),
                    Some(std::ffi::OsStr::new(""))
                )]
            );
        }
        // The lock is generated with the command's own arguments only.
        let generate = cargo_command(
            Path::new("/w"),
            &["generate-lockfile"],
            &request(&["--offline"]).args,
        );
        assert_eq!(
            generate.get_args().collect::<Vec<_>>(),
            [
                "generate-lockfile",
                "--offline",
                "--manifest-path",
                "/w/Cargo.toml"
            ]
        );
    }

    #[test]
    fn only_accepted_built_in_commands_end_or_write_the_lock() {
        let request = |values: &[&str]| {
            let values: Vec<OsString> = values.iter().map(OsString::from).collect();
            let invocation =
                crate::cli::parse_leased(values[0].to_str().expect("UTF-8"), &values[1..])
                    .expect("parses");
            crate::cli::resolution(&invocation.cargo_args)
        };
        let step = |values: &[&str], missing: bool| match lock_step(&request(values), missing) {
            LockStep::Refuse(_) => "refuse",
            LockStep::End(_) => "end",
            LockStep::Generate(_) => "generate",
        };
        // Built-in build commands: Cargo's own outcome.
        assert_eq!(step(&["test", "--locked"], true), "end");
        assert_eq!(step(&["test", "--frozen"], false), "end");
        assert_eq!(step(&["build", "--locked", "--offline"], false), "end");
        assert_eq!(step(&["test"], true), "generate");
        assert_eq!(step(&["test", "--offline"], true), "generate");
        // Uncertain or stale: the cold build's Cargo decides.
        assert_eq!(step(&["test", "--locked"], false), "refuse");
        assert_eq!(step(&["test"], false), "refuse");
        // Help, external and unknown commands, and own `-Z`: never ended
        // or given a lock by the gate.
        assert_eq!(step(&["test", "--locked", "--help"], true), "refuse");
        assert_eq!(step(&["test", "--help"], true), "refuse");
        assert_eq!(step(&["foo", "--locked"], true), "refuse");
        assert_eq!(step(&["nextest", "run", "--frozen"], false), "refuse");
        assert_eq!(step(&["clippy", "--locked"], true), "refuse");
        assert_eq!(step(&["foo"], true), "refuse");
        assert_eq!(
            step(&["test", "--locked", "-Zunstable-options"], true),
            "refuse"
        );
        assert_eq!(step(&["test", "-Zunstable-options"], true), "refuse");
    }

    /// Real Cargo in an empty scratch directory: accepted arguments reach the
    /// `-Z` refusal; anything else, including a check placed after `--`,
    /// would hit Cargo's argument error or its missing manifest instead.
    /// Forced colour on the child (`CLICOLOR_FORCE=1`, `CARGO_TERM_COLOR=always`)
    /// still gets the same answers: `cargo_accepts` forces plain output.
    #[test]
    fn parse_check_asks_cargo_without_effects() {
        let base = crate::test_fixture::task_scratch_dir();
        let dir = base.join(format!("parse-check-{:x}", std::process::id()));
        fs::create_dir(&dir).expect("scratch dir");
        let accepts = |values: &[&str], colour: bool| -> Option<bool> {
            let values: Vec<OsString> = values.iter().map(OsString::from).collect();
            let invocation =
                crate::cli::parse_leased(values[0].to_str().expect("UTF-8"), &values[1..])
                    .expect("parses");
            let check = crate::cli::resolution(&invocation.cargo_args).parse_check?;
            let mut command = Command::new(crate::CARGO);
            command.args(check).current_dir(&dir);
            if colour {
                command.env("CLICOLOR_FORCE", "1");
                command.env("CARGO_TERM_COLOR", "always");
            }
            Some(cargo_accepts(command).expect("Cargo ran"))
        };
        let cases: &[(&[&str], Option<bool>)] = &[
            (&["test", "--locked"], Some(true)),
            (
                &["build", "--offline", "--config", "net.offline=false"],
                Some(true),
            ),
            (
                &["test", "--message-format=json", "--", "--bogus"],
                Some(true),
            ),
            (&["test", "--bogus"], Some(false)),
            (&["check", "--message-format=bogus"], Some(false)),
            (&["build", "--release", "--features"], Some(false)),
            (&["nextest", "run"], None),
            (&["test", "-Zunstable-options"], None),
        ];
        for (values, expected) in cases {
            let plain = accepts(values, false);
            let coloured = accepts(values, true);
            assert_eq!(plain, *expected, "{values:?}");
            assert_eq!(coloured, plain, "coloured {values:?}");
        }
        let left: Vec<_> = fs::read_dir(&dir).expect("scratch").collect();
        fs::remove_dir(&dir).expect("parse check left no files");
        assert!(left.is_empty());
    }

    #[test]
    fn metadata_splits_packages_by_source() {
        let metadata = serde_json::json!({"packages": [
            {"name": "app", "source": null, "manifest_path": "/repo/pkg/Cargo.toml",
             "targets": [{"src_path": "/repo/shared/lib.rs"}, {"src_path": "/repo/pkg/build.rs"}]},
            {"name": "outside", "source": null, "manifest_path": "/outside/Cargo.toml", "targets": []},
            {"name": "serde", "source": "registry+https://github.com/rust-lang/crates.io-index",
             "manifest_path": "/repo/vendor/serde/Cargo.toml"},
            {"name": "dep", "source": "git+https://example.invalid/dep#abc",
             "manifest_path": "/repo/vendor/dep/Cargo.toml"},
        ]});
        let graph = resolve_graph(&metadata).expect("reads");
        let named = |items: &[(&str, &str)]| {
            items
                .iter()
                .map(|(name, path)| ((*name).to_owned(), PathBuf::from(path)))
                .collect::<Vec<_>>()
        };
        let paths = |items: &[&str]| items.iter().map(PathBuf::from).collect::<Vec<_>>();
        assert_eq!(
            graph.local,
            named(&[
                ("app", "/repo/pkg/Cargo.toml"),
                ("outside", "/outside/Cargo.toml")
            ])
        );
        assert_eq!(
            graph.foreign,
            named(&[
                ("serde", "/repo/vendor/serde/Cargo.toml"),
                ("dep", "/repo/vendor/dep/Cargo.toml")
            ])
        );
        assert_eq!(
            graph.targets,
            paths(&["/repo/shared/lib.rs", "/repo/pkg/build.rs"])
        );
        for broken in [
            serde_json::json!({}),
            serde_json::json!({"packages": [{"source": null, "manifest_path": "/r/Cargo.toml", "targets": []}]}),
            serde_json::json!({"packages": [{"name": "", "source": null, "manifest_path": "/r/Cargo.toml", "targets": []}]}),
            serde_json::json!({"packages": [{"name": "x", "manifest_path": "/r/Cargo.toml", "targets": []}]}),
            serde_json::json!({"packages": [{"name": "x", "source": 1, "manifest_path": "/r/Cargo.toml"}]}),
            serde_json::json!({"packages": [{"name": "x", "source": null, "targets": []}]}),
            serde_json::json!({"packages": [{"name": "x", "source": null, "manifest_path": "/r/Cargo.toml"}]}),
            serde_json::json!({"packages": [{"name": "x", "source": null, "manifest_path": "/r/Cargo.toml",
                                             "targets": [{"name": "x"}]}]}),
        ] {
            assert!(resolve_graph(&broken).is_err(), "{broken}");
        }
    }

    #[test]
    fn only_paths_under_the_checkout_count() {
        let top = Path::new("/repo");
        let manifests = [
            "/repo/Cargo.toml",
            "/repo/codegen/Cargo.toml",
            "/repo/vendor/pathmac/Cargo.toml",
            "/repo-other/Cargo.toml",
            "/outside/Cargo.toml",
        ]
        .map(PathBuf::from);
        let dirs = package_dirs(top, &manifests).expect("dirs");
        assert_eq!(dirs, set(&["", "codegen", "vendor/pathmac"]));
        let twice = ["/repo/a/Cargo.toml", "/repo/a/Cargo.toml"].map(PathBuf::from);
        assert!(package_dirs(top, &twice).is_err());
        let sources = ["/repo/shared/lib.rs", "/repo-other/lib.rs"].map(PathBuf::from);
        assert_eq!(
            contained(top, &sources).expect("contained"),
            set(&["shared/lib.rs"])
        );
    }

    #[test]
    fn every_local_input_refreshes_and_vendored_sources_do_not() {
        // Classification never reads manifests or sources: an escaped build
        // key, a default build.rs, a current_dir() script and a proc-macro
        // caller refresh like any other local package's files.
        let listed = [
            "Cargo.toml",
            "Cargo.lock",
            "src/lib.rs",
            "codegen/Cargo.toml",
            "codegen/gen.rs",
            "docs/notes.md",
            "vendor/serde/Cargo.toml",
            "vendor/serde/src/lib.rs",
            "vendor/serde/local/Cargo.toml",
            "vendor/serde/local/src/lib.rs",
        ]
        .map(str::to_owned);
        let local = set(&["", "codegen", "vendor/serde/local"]);
        let foreign = set(&["vendor/serde"]);
        assert_eq!(
            owned_files(&local, &foreign, &set(&[]), &listed).expect("covered"),
            [
                "Cargo.toml",
                "Cargo.lock",
                "src/lib.rs",
                "codegen/Cargo.toml",
                "codegen/gen.rs",
                "docs/notes.md",
                "vendor/serde/local/Cargo.toml",
                "vendor/serde/local/src/lib.rs"
            ]
        );
        // A virtual workspace: the member's target lies outside its
        // directory, and unowned files refresh too.
        let virtual_listed = [
            "Cargo.toml",
            "pkg/Cargo.toml",
            "pkg/src/main.rs",
            "shared/lib.rs",
            "vendor/dep/Cargo.toml",
            "vendor/dep/lib.rs",
        ]
        .map(str::to_owned);
        assert_eq!(
            owned_files(
                &set(&["pkg"]),
                &set(&["vendor/dep"]),
                &set(&["shared/lib.rs"]),
                &virtual_listed
            )
            .expect("covered"),
            [
                "Cargo.toml",
                "pkg/Cargo.toml",
                "pkg/src/main.rs",
                "shared/lib.rs"
            ]
        );
        // A prefix is not a parent directory.
        let prefix = ["pla/Cargo.toml", "plain/lib.rs"].map(str::to_owned);
        assert_eq!(
            owned_files(&set(&["pla"]), &set(&["plain"]), &set(&[]), &prefix).expect("covered"),
            ["pla/Cargo.toml"]
        );
        // A manifest or target source Git cannot see refuses.
        assert!(owned_files(&set(&["ignored"]), &set(&[]), &set(&[]), &listed).is_err());
        assert!(owned_files(&set(&[""]), &set(&[]), &set(&["gen/out.rs"]), &listed).is_err());
        // A local target inside a registry or Git package is ambiguous.
        let vendored_target = set(&["vendor/serde/src/lib.rs"]);
        assert!(owned_files(&local, &foreign, &vendored_target, &listed).is_err());
    }

    #[test]
    fn untrusted_or_foreign_affine_slots_refuse_the_gate() {
        let unused = Path::new("/unused-slot");
        assert!(prepare(
            Path::new("/b"),
            unused,
            &Prior::Unknown,
            &Resolution::default()
        )
        .is_err());
        let affine = Prior::Known(Built::Affine(PathBuf::from("/a")));
        assert!(prepare(Path::new("/b"), unused, &affine, &Resolution::default()).is_err());
        assert_eq!(affine.foreign(Path::new("/b")), Some(PathBuf::from("/a")));
        let own = prepare(Path::new("/a"), unused, &affine, &Resolution::default())
            .expect("own affine slot");
        assert!(!own.cross && own.describe().is_none());
        assert!(own
            .disabled_notice()
            .is_some_and(|line| line.contains("this slot was built without the gate")));
        assert!(
            matches!(own.finish(Path::new("/a")), Some(Built::Affine(path)) if path == Path::new("/a"))
        );
        assert!(Prior::Unknown.unchanged().is_none() && Prior::Fresh.unchanged().is_none());
    }

    #[test]
    fn version_check_runs_where_the_command_runs() {
        let command = version_command();
        assert_eq!(command.get_current_dir(), None);
        let args: Vec<_> = command.get_args().collect();
        assert_eq!(args, ["-V"]);
    }

    #[test]
    fn only_exact_verified_cargo_releases_share() {
        for version in [
            "cargo 1.95.0 (f2d3ce0bd 2026-03-21)",
            "cargo 1.96.1 (356927216 2026-06-26)",
            "cargo 1.97.1 (c980f4866 2026-06-30)",
            "cargo 1.98.1 (797e8a9bc 2026-08-05)",
            "cargo 1.99.1 (5f94df478 2026-08-27)",
            "cargo 1.100.0 (3acc79c0c 2026-11-05)",
        ] {
            assert!(is_verified(version), "{version}");
        }
        for version in [
            "cargo 1.94.1 (29ea6fb6a 2026-03-24)",
            "cargo 1.96.0 (356927216 2026-06-26)",
            "cargo 1.97.0 (c980f4866 2026-06-30)",
            "cargo 1.99.1 (0123456789 2026-08-27)",
            "cargo 1.100.0 (5f94df478 2026-08-27)",
            "cargo 1.100.1 (3acc79c0c 2026-11-05)",
            "cargo 1.97.1",
            "",
        ] {
            assert!(!is_verified(version), "{version}");
        }
        let fresh = Gate::without_gate(
            "cargo 1.94.1 (29ea6fb6a 2026-03-24) is not a Cargo release Oxide verified",
            "Switch to a verified Cargo release.",
        );
        assert!(fresh
            .disabled_notice()
            .is_some_and(|line| line.starts_with("freshness gate off: cargo 1.94.1")));
        assert!(fresh
            .finish(Path::new("/checkout"))
            .is_some_and(|built| matches!(built, Built::Affine(_))));
    }

    #[test]
    fn origin_round_trips_and_refuses_unknown_fields() {
        let origin = Origin {
            checkout: PathBuf::from("/a"),
            content: content("t", &[("x", "1")]),
            content_version: CONTENT_VERSION,
            anchor_ns: 7,
            uncertain: BTreeSet::from(["x".to_owned()]),
        };
        let bytes = serde_json::to_vec(&origin).expect("serialise");
        let back: Origin = serde_json::from_slice(&bytes).expect("parse");
        assert_eq!(back.content, origin.content);
        assert_eq!(back.content_version, CONTENT_VERSION);
        // A legacy record parses with an empty schema and version 0.
        let legacy: Origin = serde_json::from_str(
            r#"{"checkout":"/a","content":{"tree":"t","dirty":{}},"anchor_ns":1,"uncertain":[]}"#,
        )
        .expect("legacy");
        assert_eq!(legacy.content_version, 0);
        assert!(legacy.content.submodules.is_empty());
        assert!(!legacy.content.has_submodules);
        assert!(serde_json::from_str::<Origin>(
            r#"{"checkout":"/a","content":{"tree":"t","dirty":{}},"anchor_ns":1,"uncertain":[],"extra":1}"#
        )
        .is_err());
        assert!(serde_json::from_str::<Origin>(
            r#"{"checkout":"/a","content":{"tree":"t","dirty":{},"extra":1},"anchor_ns":1,"uncertain":[]}"#
        )
        .is_err());
    }

    #[test]
    fn submodule_states_serialize_both_supported_shapes() {
        let states = BTreeMap::from([
            ("absent".to_owned(), SubmoduleState::Uninitialized),
            (
                "pinned".to_owned(),
                SubmoduleState::Exact {
                    head: "abc".to_owned(),
                    raw: "def".to_owned(),
                },
            ),
        ]);
        let json = serde_json::to_value(&states).expect("serialise");
        assert_eq!(json["absent"], serde_json::json!("uninit"));
        assert_eq!(
            json["pinned"],
            serde_json::json!({"exact": {"head": "abc", "raw": "def"}})
        );
        let back: BTreeMap<String, SubmoduleState> = serde_json::from_value(json).expect("parse");
        assert_eq!(back, states);
        assert!(serde_json::from_str::<SubmoduleState>(r#"{"exact":{"head":"h"}}"#).is_err());
        assert!(serde_json::from_str::<SubmoduleState>(r#"{"dirty":true}"#).is_err());
    }

    #[test]
    fn a_legacy_record_never_vouches_for_a_checkout_with_gitlinks() {
        let mut current = content("t", &[]);
        assert!(compatible(&origin_with(0, current.clone()), &current).is_ok());
        assert!(compatible(&origin_with(CONTENT_VERSION, current.clone()), &current).is_ok());
        assert!(compatible(&origin_with(CONTENT_VERSION + 1, current.clone()), &current).is_err());
        current
            .submodules
            .insert("sub".to_owned(), SubmoduleState::Uninitialized);
        assert!(compatible(&origin_with(0, current.clone()), &current).is_err());
        assert!(compatible(&origin_with(CONTENT_VERSION, current.clone()), &current).is_ok());
        assert!(compatible(&origin_with(2, current.clone()), &current).is_err());
    }

    #[test]
    fn a_version_one_record_without_submodule_state_refuses_gitlinks() {
        // The field is absent from this record even though it claims version
        // 1; it must not be treated as an empty, equivalent state.
        let legacy: Origin = serde_json::from_str(
            r#"{"checkout":"/a","content":{"tree":"t","dirty":{}},"content_version":1,"anchor_ns":1,"uncertain":[]}"#,
        )
        .expect("parses");
        assert!(!legacy.content.has_submodules);
        let mut current = content("t", &[]);
        assert!(compatible(&legacy, &current).is_ok());
        current
            .submodules
            .insert("sub".to_owned(), SubmoduleState::Uninitialized);
        assert!(compatible(&legacy, &current).is_err());
        // A written record always carries the field, even when empty.
        let written = serde_json::to_value(origin_with(CONTENT_VERSION, content("t", &[])))
            .expect("serialise");
        assert!(written["content"].get("submodules").is_some());
    }

    #[test]
    fn git_calls_disable_submodule_recursion_and_fsmonitor() {
        let command = git_command(Path::new("/w"), &["status"]);
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            [
                "-c",
                "submodule.recurse=0",
                "-c",
                "core.fsmonitor=false",
                "status"
            ]
        );
        assert_eq!(command.get_current_dir(), Some(Path::new("/w")));
        let envs: Vec<_> = command.get_envs().collect();
        for (name, value) in [("GIT_OPTIONAL_LOCKS", "0"), ("GIT_TERMINAL_PROMPT", "0")] {
            assert!(
                envs.iter()
                    .any(|(key, env)| *key == std::ffi::OsStr::new(name)
                        && *env == Some(std::ffi::OsStr::new(value))),
                "{name} missing from {envs:?}"
            );
        }
    }

    #[test]
    fn git_stdout_is_capped_cumulatively() {
        let mut git = Git::new();
        assert!(git.charge(MAX_GIT_BYTES / 2).is_ok());
        assert!(git.charge(MAX_GIT_BYTES / 2).is_ok());
        assert!(git.charge(1).is_err());
        let mut exhausted = Git::new();
        assert!(exhausted.charge(MAX_GIT_BYTES).is_ok());
        assert!(exhausted.charge(0).is_ok());
        assert!(exhausted.charge(1).is_err());
    }

    #[test]
    fn pipe_settlement_shares_the_call_deadline() {
        use std::cell::Cell;
        let start = Instant::now();
        let deadline = start + Duration::from_millis(500);
        let clock = Cell::new(start + Duration::from_millis(400));
        let observed = settle_pipes(
            deadline,
            Duration::from_secs(5),
            || clock.get(),
            |left| {
                clock.set(clock.get() + Duration::from_millis(30));
                left
            },
            |left| {
                clock.set(clock.get() + Duration::from_millis(70));
                left
            },
            Some(|left| left),
        );
        assert_eq!(
            observed,
            (
                Duration::from_millis(100),
                Duration::from_millis(70),
                Some(Duration::ZERO)
            )
        );
        clock.set(start);
        let observed = settle_pipes(
            deadline,
            Duration::from_millis(40),
            || clock.get(),
            |left| left,
            |left| left,
            Some(|left| left),
        );
        assert_eq!(
            observed,
            (
                Duration::from_millis(40),
                Duration::from_millis(40),
                Some(Duration::from_millis(40))
            )
        );
    }

    #[test]
    fn retained_git_pipe_refuses_within_the_call_deadline() {
        // Keep the pipes open past the coarse ceiling, but let the test stop
        // its own background shell without signaling a potentially reused PID.
        let (dir, stop) = held_pipe_fixture("call-deadline");
        let done = dir.join("done");
        let quote = |path: &Path| path.to_string_lossy().replace('\'', "'\\''");
        let alias = format!(
            "alias.hold=! (i=0; while [ \"$i\" -lt 300 ] && [ ! -f '{}' ]; do sleep 0.1; i=$((i + 1)); done; : > '{}') &",
            quote(&stop), quote(&done)
        );
        let mut git = Git::new();
        git.call_time = Duration::from_millis(500);
        git.settle_time = Duration::from_secs(5);
        let started = Instant::now();
        let result = git.run(Path::new("/"), &["-c", &alias, "hold"], None);
        let elapsed = started.elapsed();
        fs::write(&stop, "").expect("stop held-pipe child");
        let cleanup_deadline = Instant::now() + Duration::from_secs(15);
        while !done.exists() && Instant::now() < cleanup_deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(done.exists(), "held-pipe child did not stop");
        fs::remove_dir_all(&dir).expect("remove own fixture");
        let error = result.expect_err("a retained pipe must refuse");
        assert!(error.contains("in time"), "{error}");
        assert!(elapsed >= Duration::from_millis(400), "{elapsed:?}");
        // Controlled time checks the shared deadline; this generous ceiling
        // catches hangs while allowing the host to deschedule the test.
        assert!(elapsed < Duration::from_secs(15), "{elapsed:?}");
    }

    #[test]
    fn submodule_state_changes_differ_without_a_tree_change() {
        let mut a = content("t", &[("same", "1")]);
        let mut b = content("t", &[("same", "1")]);
        assert!(submodule_differences(&a, &b).is_empty());
        let uninit = SubmoduleState::Uninitialized;
        let exact = SubmoduleState::Exact {
            head: "h".to_owned(),
            raw: "r".to_owned(),
        };
        a.submodules.insert("sub".to_owned(), uninit.clone());
        assert_eq!(
            submodule_differences(&a, &b)
                .into_iter()
                .collect::<Vec<_>>(),
            ["sub"]
        );
        b.submodules.insert("sub".to_owned(), exact.clone());
        assert_eq!(
            submodule_differences(&a, &b)
                .into_iter()
                .collect::<Vec<_>>(),
            ["sub"]
        );
        a.submodules.insert("sub".to_owned(), exact);
        assert!(submodule_differences(&a, &b).is_empty());
        let other = SubmoduleState::Exact {
            head: "h".to_owned(),
            raw: "other".to_owned(),
        };
        b.submodules.insert("sub".to_owned(), other);
        assert_eq!(
            submodule_differences(&a, &b)
                .into_iter()
                .collect::<Vec<_>>(),
            ["sub"]
        );
    }

    #[test]
    fn declared_gitlinks_come_from_a_matching_index_and_head() {
        let oid = "1111111111111111111111111111111111111111";
        let file = "2222222222222222222222222222222222222222";
        let index = [
            format!("H 160000 {oid} 0\tsub"),
            format!("H 100644 {file} 0\tCargo.toml"),
        ];
        let tree = [
            format!("160000 commit {oid}\tsub"),
            format!("100644 blob {file}\tCargo.toml"),
        ];
        assert_eq!(
            declared_gitlinks(&index, &tree).expect("declares"),
            BTreeMap::from([("sub".to_owned(), oid.to_owned())])
        );
        // Any disagreement, index flag or stage refuses.
        let changed = [format!("H 160000 {file} 0\tsub")];
        assert!(declared_gitlinks(&changed, &tree).is_err());
        let assume = [format!("h 160000 {oid} 0\tsub")];
        assert!(declared_gitlinks(&assume, &tree).is_err());
        let sparse = [format!("S 160000 {oid} 0\tsub")];
        assert!(declared_gitlinks(&sparse, &tree).is_err());
        let unmerged = [format!("M 160000 {oid} 1\tsub")];
        assert!(declared_gitlinks(&unmerged, &tree).is_err());
        assert!(declared_gitlinks(&[], &tree).is_err());
        assert!(declared_gitlinks(&index, &tree[1..]).is_err());
        let escaped = [format!("H 160000 {oid} 0\t../sub")];
        let escaped_tree = [format!("160000 commit {oid}\t../sub")];
        assert!(declared_gitlinks(&escaped, &escaped_tree).is_err());
        let many: Vec<String> = (0..=MAX_SUBMODULES)
            .map(|index| format!("H 160000 {oid} 0\tsub{index}"))
            .collect();
        let many_tree: Vec<String> = (0..=MAX_SUBMODULES)
            .map(|index| format!("160000 commit {oid}\tsub{index}"))
            .collect();
        assert!(declared_gitlinks(&many, &many_tree).is_err());
    }

    #[test]
    fn only_plain_repository_paths_are_covered() {
        for path in ["sub", "a/b", "a b", "ü"] {
            assert!(valid_repo_path(path), "{path}");
        }
        for path in ["", "/abs", "../x", "a/../b", "a/./b", "a\nb", "."] {
            assert!(!valid_repo_path(path), "{path}");
        }
    }

    #[test]
    fn a_double_quoted_stdin_path_is_refused_before_git_runs() {
        let mut git = Git::new();
        let refusal = hash_objects(&mut git, Path::new("."), &["\"quoted.txt".to_owned()])
            .expect_err("a leading double quote must be refused");
        assert_eq!(refusal, "a listed path starts with a double quote");
    }

    #[test]
    fn raw_digest_is_ordered_and_deterministic() {
        let paths = ["a".to_owned(), "b".to_owned()];
        let digests = ["1".to_owned(), "2".to_owned()];
        assert_eq!(raw_digest(&paths, &digests), raw_digest(&paths, &digests));
        assert_ne!(
            raw_digest(&paths, &digests),
            raw_digest(
                &["b".to_owned(), "a".to_owned()],
                &["2".to_owned(), "1".to_owned()]
            )
        );
        assert_eq!(raw_digest(&[], &[]).len(), 64);
    }

    #[test]
    fn module_store_refuses_a_redirected_modules_root() {
        let base = crate::test_fixture::task_scratch_dir();
        let dir = base.join(format!("modules-{:x}", std::process::id()));
        let real = dir.join("real");
        let redirected = dir.join("redirected");
        let outside = dir.join("outside");
        for common in [&real, &redirected, &outside] {
            fs::create_dir_all(common).expect("scratch dir");
        }
        fs::create_dir(real.join("modules")).expect("modules dir");
        std::os::unix::fs::symlink(&outside, redirected.join("modules")).expect("modules link");
        assert_eq!(module_store(&real), Ok(real.join("modules")));
        let error = module_store(&redirected).expect_err("a symlinked store must refuse");
        assert!(error.contains("not a real directory"), "{error}");
        assert!(module_store(&outside).is_err());
        fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn refresh_skips_only_declared_gitlink_directories() {
        let base = crate::test_fixture::task_scratch_dir();
        let dir = base.join(format!("refresh-{:x}", std::process::id()));
        fs::create_dir(&dir).expect("scratch dir");
        let declared = dir.join("sub");
        let plain = dir.join("plain");
        fs::create_dir(&declared).expect("declared dir");
        fs::create_dir(&plain).expect("plain dir");
        fs::write(declared.join("inner.rs"), b"fn main() {}").expect("inner file");
        let anchor = now_ns();
        let mut states = BTreeMap::new();
        states.insert("sub".to_owned(), SubmoduleState::Uninitialized);
        let before = mtime_ns(&fs::symlink_metadata(&declared).expect("stat"));
        assert_eq!(
            refresh(&dir, &["sub".to_owned()], anchor, &states).expect("skips"),
            0
        );
        assert_eq!(
            mtime_ns(&fs::symlink_metadata(&declared).expect("stat")),
            before
        );
        // A declared child's own tracked file is an ordinary file input.
        assert_eq!(
            refresh(&dir, &["sub/inner.rs".to_owned()], anchor, &states).expect("touches"),
            1
        );
        // Any other directory keeps the old refusal.
        assert!(refresh(&dir, &["plain".to_owned()], anchor, &states).is_err());
        fs::remove_dir_all(&dir).expect("cleanup");
    }

    /// Real Cargo 1.100.0, the second checkout of one slot. A file copied
    /// with an old mtime is fresh to Cargo and keeps the first checkout's
    /// output (the control). The gate's own refresh makes it stale, so the
    /// unit rebuilds and prints the second checkout's value.
    #[test]
    fn cross_checkout_reuse_refreshes_and_rebuilds_on_1_100() {
        use crate::cargo_layout::support::{cargo_1_100, toolchain_installed, Fixture};
        if !toolchain_installed() {
            eprintln!("skipped: Cargo 1.100.0 is not installed");
            return;
        }
        let root = Fixture::new("gate-1-100");
        let first = root.0.join("first");
        let second = root.0.join("second");
        let slot = root.0.join("slot/build");
        for checkout in [&first, &second] {
            fs::create_dir_all(checkout.join("src")).expect("checkout");
            fs::write(
                checkout.join("Cargo.toml"),
                "[package]\nname = \"probe\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            )
            .expect("manifest");
        }
        fs::write(first.join("src/lib.rs"), "pub fn f() -> u32 { 1 }\n").expect("lib");
        fs::write(
            first.join("src/main.rs"),
            "fn main() { println!(\"{}\", probe::f()); }\n",
        )
        .expect("main");
        fs::write(
            second.join("src/main.rs"),
            fs::read(first.join("src/main.rs")).expect("main"),
        )
        .expect("second main");
        // The second checkout's library differs and carries an old mtime, as a copy might.
        fs::write(second.join("src/lib.rs"), "pub fn f() -> u32 { 2 }\n").expect("second lib");
        let old = std::process::Command::new("touch")
            .args(["-t", "202001010000"])
            .arg(second.join("src/lib.rs"))
            .status()
            .expect("touch");
        assert!(old.success());

        let run = |checkout: &Path| {
            let output = cargo_1_100(checkout)
                .args(["run", "-q"])
                .env("CARGO_BUILD_BUILD_DIR", &slot)
                .env("CARGO_TERM_COLOR", "never")
                .output()
                .expect("cargo run");
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8_lossy(&output.stdout).trim().to_owned()
        };
        assert_eq!(run(&first), "1");
        assert!(crate::cargo_layout::holds_v2_build(&slot.join("debug")));
        // Check Cargo's actual v2 fingerprint and dep-info, which Cargo itself
        // uses when the gate refreshes checkout files.
        let package = slot.join("debug/build/probe");
        let mut decoded_units = 0;
        for entry in fs::read_dir(package).expect("unit directories") {
            let fingerprint = entry.expect("unit").path().join("fingerprint");
            for entry in fs::read_dir(&fingerprint).expect("fingerprint directory") {
                let entry = entry.expect("fingerprint entry");
                let name = entry.file_name().to_string_lossy().into_owned();
                let Some(unit) = name.strip_prefix("dep-") else {
                    continue;
                };
                let bytes = fs::read(entry.path()).expect("encoded dep-info");
                assert!(
                    bytes.windows(4).any(|window| window == b"src/"),
                    "dep-info names a package-root-relative source"
                );
                let json = fs::read(fingerprint.join(format!("{unit}.json")))
                    .expect("unit fingerprint JSON");
                let json: serde_json::Value = serde_json::from_slice(&json).expect("JSON");
                assert_eq!(json["local"][0]["CheckDepInfo"]["fingerprint"], "mtime");
                assert!(fingerprint.join(unit).is_file(), "unit fingerprint hash");
                decoded_units += 1;
            }
        }
        assert!(decoded_units >= 2, "library and binary dep-info");
        let anchor_ns = now_ns();

        // Control: without the gate's refresh, Cargo 1.100.0 keeps the stale unit.
        assert_eq!(
            run(&second),
            "1",
            "the mtime rule must make the old copy fresh"
        );

        let refreshed = refresh(
            &second,
            &["src/lib.rs".to_owned()],
            anchor_ns,
            &BTreeMap::new(),
        )
        .expect("refresh");
        assert_eq!(refreshed, 1);
        assert_eq!(
            run(&second),
            "2",
            "the refreshed file must rebuild the unit"
        );
        let warm = cargo_1_100(&second)
            .args(["run", "-v"])
            .env("CARGO_BUILD_BUILD_DIR", &slot)
            .output()
            .expect("warm cargo run");
        assert!(warm.status.success());
        let stderr = String::from_utf8_lossy(&warm.stderr);
        assert!(stderr.contains("Fresh probe"), "{stderr}");
        assert!(!stderr.contains("Compiling probe"), "{stderr}");

        // A tracked input redirecting outside this checkout must refuse
        // rather than touch the other checkout's file.
        let outside = first.join("src/lib.rs");
        let before = mtime_ns(&fs::metadata(&outside).expect("outside file"));
        std::os::unix::fs::symlink(&outside, second.join("src/outside.rs"))
            .expect("outside symlink");
        let refusal = refresh(
            &second,
            &["src/outside.rs".to_owned()],
            anchor_ns,
            &BTreeMap::new(),
        )
        .expect_err("outside symlink must refuse");
        assert!(refusal.contains("links outside the checkout"), "{refusal}");
        assert_eq!(
            mtime_ns(&fs::metadata(outside).expect("outside file")),
            before
        );
    }

    /// Real Cargo 1.100.0 refuses to create a lock file under `--locked`,
    /// with the wording the gate's refusal detection matches.
    #[test]
    fn locked_refusal_wording_matches_1_100() {
        use crate::cargo_layout::support::{cargo_1_100, toolchain_installed, Fixture};
        if !toolchain_installed() {
            eprintln!("skipped: Cargo 1.100.0 is not installed");
            return;
        }
        let root = Fixture::new("lock-1-100");
        fs::create_dir_all(root.0.join("src")).expect("src");
        fs::write(
            root.0.join("Cargo.toml"),
            "[package]\nname = \"probe\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .expect("manifest");
        fs::write(root.0.join("src/lib.rs"), "").expect("lib");
        let output = cargo_1_100(&root.0)
            .args(["build", "--locked"])
            .output()
            .expect("cargo build");
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains(LOCK_REFUSAL));
    }

    fn held_pipe_fixture(label: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos());
        let dir = crate::test_fixture::temp_dir().join(format!(
            "oxide-freshness-{label}-{}-{nonce}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("fixture");
        let pidfile = dir.join("pid");
        (dir, pidfile)
    }

    #[allow(unsafe_code, reason = "Calls libc kill")]
    fn assert_gone(pid: i32) {
        let deadline = Instant::now() + Duration::from_secs(5);
        // SAFETY: signal 0 only probes the PID this test started.
        while unsafe { libc::kill(pid, 0) } == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        // SAFETY: as above.
        assert_ne!(unsafe { libc::kill(pid, 0) }, 0, "the grandchild survived");
    }

    fn read_pid(pidfile: &std::path::Path) -> i32 {
        fs::read_to_string(pidfile)
            .expect("the grandchild's pid")
            .trim()
            .parse()
            .expect("a pid")
    }

    /// Regression: a timed-out `git` call killed only its direct child, so a
    /// grandchild that inherited the pipes kept running unseen. The whole
    /// group is stopped now.
    #[test]
    fn a_timed_out_git_call_leaves_no_grandchild() {
        let (dir, pidfile) = held_pipe_fixture("git-group");
        let mut command = Command::new("/bin/sh");
        command.args([
            "-c",
            "sleep 20 & echo $! > \"$1\"; wait",
            "oxide-test",
            pidfile.to_str().expect("UTF-8 path"),
        ]);
        let error = run_bounded(
            "test",
            command,
            None,
            Duration::from_millis(400),
            Duration::from_millis(100),
        )
        .err()
        .expect("a timed-out call is refused");
        assert!(error.contains("did not finish in time"), "{error}");
        assert_gone(read_pid(&pidfile));
        fs::remove_dir_all(&dir).expect("remove own fixture");
    }

    /// Regression: a timed-out Cargo call killed only its direct child, so a
    /// process it started outlived it. The group is stopped now, and the
    /// timeout is reported as itself, not as a later pipe-settle error.
    #[test]
    fn a_timed_out_cargo_call_reports_the_timeout_and_stops_its_group() {
        let (dir, pidfile) = held_pipe_fixture("cargo-group");
        let mut command = Command::new("/bin/sh");
        command.args([
            "-c",
            "sleep 20 & echo $! > \"$1\"; wait",
            "oxide-test",
            pidfile.to_str().expect("UTF-8 path"),
        ]);
        let error = run_cargo_bounded(command, 1024, Duration::from_millis(300), None)
            .err()
            .expect("a timed-out call is refused");
        assert!(matches!(error, CallError::TimedOut), "{error:?}");
        assert_gone(read_pid(&pidfile));
        fs::remove_dir_all(&dir).expect("remove own fixture");
    }

    /// The work allowance starts once the child is clear of the lock, pauses
    /// for a later wait and never passes the admission deadline. Driven with
    /// synthetic instants, so it cannot flake.
    #[test]
    fn the_work_clock_pauses_while_the_probe_waits() {
        let start = Instant::now();
        let at = |secs: u64| start + Duration::from_secs(secs);
        let mut clock = WorkClock::new(Duration::from_secs(60), None);
        clock.pause(start);
        assert_eq!(clock.deadline(), None);
        assert!(!clock.expired(at(500)));
        clock.run(at(500));
        assert_eq!(clock.deadline(), Some(at(560)));
        clock.pause(at(510));
        assert!(!clock.expired(at(570)));
        clock.run(at(570));
        assert_eq!(clock.deadline(), Some(at(620)));
        assert!(!clock.expired(at(619)));
        assert!(clock.expired(at(620)));

        let mut capped = WorkClock::new(Duration::from_secs(60), Some(at(30)));
        capped.run(start);
        assert_eq!(capped.deadline(), Some(at(30)));
        capped.pause(at(10));
        capped.run(at(20));
        assert_eq!(capped.deadline(), Some(at(30)));
    }

    /// One tiny offline project and its fixture Cargo home, for the
    /// package-cache lock tests. The caller holds the lock file itself.
    fn lock_fixture(label: &str) -> (PathBuf, PathBuf, PathBuf) {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos());
        let dir = crate::test_fixture::temp_dir().join(format!(
            "oxide-freshness-{label}-{}-{nonce}",
            std::process::id()
        ));
        let home = dir.join("home");
        fs::create_dir_all(dir.join("src")).expect("fixture project");
        fs::create_dir_all(&home).expect("fixture Cargo home");
        fs::write(
            dir.join("Cargo.toml"),
            "[package]\nname = \"lock\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .expect("manifest");
        fs::write(
            dir.join("Cargo.lock"),
            "version = 4\n\n[[package]]\nname = \"lock\"\nversion = \"0.1.0\"\n",
        )
        .expect("lock file");
        fs::write(dir.join("src/lib.rs"), "").expect("target");
        let lock = home.join(".package-cache");
        (dir, home, lock)
    }

    fn lock_metadata_command(dir: &Path, home: &Path) -> Command {
        let mut command = Command::new(crate::CARGO);
        command
            .args([
                "metadata",
                "--offline",
                "--locked",
                "--format-version",
                "1",
                "--manifest-path",
            ])
            .arg(dir.join("Cargo.toml"))
            .env("CARGO_HOME", home);
        command
    }

    /// A fixture holder process keeping the lock exclusively for `hold`.
    /// It is its own process, as a real holder is: the wait classification
    /// names holders by process, so a lock held by this test process would
    /// be invisible to it. Dropping the holder kills it and frees the lock.
    struct LockHolder(std::process::Child);

    impl Drop for LockHolder {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn hold_lock(lock: &Path, hold: Duration, shared: bool) -> LockHolder {
        fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock)
            .expect("fixture package-cache lock");
        let ready = lock.with_file_name("holder-ready");
        let _ = fs::remove_file(&ready);
        let holder = Command::new("python3")
            .args([
                "-c",
                "import fcntl,sys,time; f=open(sys.argv[1],'r+'); \
                 fcntl.flock(f, fcntl.LOCK_SH if sys.argv[3]=='sh' else fcntl.LOCK_EX); \
                 open(sys.argv[4],'w').write('x'); time.sleep(float(sys.argv[2]))",
            ])
            .arg(lock)
            .arg(hold.as_secs_f64().to_string())
            .arg(if shared { "sh" } else { "ex" })
            .arg(&ready)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("fixture lock holder");
        // Wait until the holder signals it really holds the lock, rather
        // than assuming a startup delay: the probe below must meet a held
        // lock. Works for a shared hold, which no exclusive probe can see.
        let limit = Instant::now() + Duration::from_secs(10);
        while !ready.exists() {
            assert!(Instant::now() < limit, "fixture holder never took the lock");
            std::thread::sleep(Duration::from_millis(10));
        }
        LockHolder(holder)
    }

    /// Run the fixture's metadata call with this much work time and `wait`.
    fn waiting_metadata(
        dir: &Path,
        home: &Path,
        lock: &Path,
        work: Duration,
        wait: &mut CacheWait,
    ) -> Result<CargoOutput, CallError> {
        run_cargo_bounded(
            lock_metadata_command(dir, home),
            MAX_METADATA_BYTES,
            work,
            Some(LockWait {
                path: lock,
                wait,
                look: cargo_lock::look,
            }),
        )
    }

    /// A metadata call blocked on another process's package-cache lock ends
    /// as the lock's refusal at the admission deadline, naming the holder and
    /// its mode. An ordinary timeout would send the command to a slot that
    /// waits on the same lock. Cargo acquires the cache exclusively, so a
    /// shared holder blocks it just as an exclusive one does.
    #[test]
    fn a_metadata_call_blocked_on_the_package_cache_lock_is_a_lock_refusal() {
        for (label, shared, mode) in [
            ("cache-lock", false, "held exclusively"),
            ("cache-lock-shared", true, "held under a shared lock"),
        ] {
            let (dir, home, lock) = lock_fixture(label);
            let held = hold_lock(&lock, Duration::from_secs(3600), shared);
            let started = Instant::now();
            let mut wait = CacheWait::new(Some(started + Duration::from_secs(3)));
            let error = waiting_metadata(&dir, &home, &lock, Duration::from_secs(60), &mut wait)
                .err()
                .expect("the held lock stalls the call");
            assert!(started.elapsed() < Duration::from_secs(10));
            assert!(
                matches!(error, CallError::LockWait(Expiry::Deadline)),
                "{error:?}"
            );
            match call_refusal(&error, Some(&lock), &wait) {
                Refusal::CacheLock(message) => {
                    for part in [
                        "package-cache lock blocked the freshness check",
                        mode,
                        &format!("open by pid {} ", held.0.id()),
                        "no other slot was tried",
                        "the admission deadline passed",
                    ] {
                        assert!(message.contains(part), "{part}: {message}");
                    }
                }
                other => panic!("expected the lock refusal, got {other:?}"),
            }
            assert!(wait.waited(Instant::now()) > Duration::from_secs(1));
            drop(held);
            fs::remove_dir_all(&dir).expect("remove own fixture");
        }
    }

    /// Regression (oxide#505): a lock hold longer than the probe's work
    /// allowance does not spend that allowance. The holder is a real shared
    /// `flock`, so the wait is observed, not assumed, and no slot is returned.
    #[test]
    fn a_metadata_call_waits_out_a_lock_hold_longer_than_its_work_allowance() {
        let (dir, home, lock) = lock_fixture("cache-lock-wait");
        let hold = Duration::from_secs(5);
        let holder = hold_lock(&lock, hold, true);
        let work = Duration::from_secs(4);
        let started = Instant::now();
        let mut wait = CacheWait::new(None);
        let output = waiting_metadata(&dir, &home, &lock, work, &mut wait)
            .expect("the call waits out the hold and then answers");
        let elapsed = started.elapsed();
        drop(holder);
        assert!(
            output.status.success(),
            "metadata failed: {}",
            output.stderr
        );
        assert!(
            elapsed > work,
            "the call returned in {elapsed:?} without waiting out the {hold:?} hold"
        );
        fs::remove_dir_all(&dir).expect("remove own fixture");
    }

    /// Regression (oxide#550 review): when `lsof` cannot run, a holder that
    /// arrives after the lease is still waited out past the work allowance and
    /// past the point where a seen wait returns the slot. A holder that stays
    /// ends the wait at the no-progress limit, as the lock's refusal.
    #[test]
    fn a_blind_wait_keeps_the_no_progress_limit_and_the_slot() {
        fn blind(_: i32, lock: &Path) -> cargo_lock::Look {
            if cargo_lock::exclusively_held(lock) {
                cargo_lock::Look::Blind
            } else {
                cargo_lock::Look::Clear
            }
        }
        for (hold, stalled) in [(4, 60), (3600, 4)] {
            let (dir, home, lock) = lock_fixture("cache-lock-blind");
            let _holder = hold_lock(&lock, Duration::from_secs(hold), false);
            let mut wait = CacheWait::with_limits(
                None,
                crate::cache_wait::Limits {
                    stalled: Duration::from_secs(stalled),
                    total: Duration::from_secs(120),
                    keep_slot: Duration::from_secs(1),
                },
            );
            let result = run_cargo_bounded(
                lock_metadata_command(&dir, &home),
                MAX_METADATA_BYTES,
                Duration::from_secs(2),
                Some(LockWait {
                    path: &lock,
                    wait: &mut wait,
                    look: blind,
                }),
            );
            let waited = wait.waited(Instant::now());
            assert!(waited > Duration::from_secs(2), "{waited:?}");
            match result {
                Ok(output) => {
                    assert!(hold < stalled, "the stuck holder was not refused");
                    assert!(output.status.success(), "{}", output.stderr);
                }
                Err(error) => {
                    assert!(hold > stalled, "a build was lost: {error:?}");
                    match call_refusal(&error, Some(&lock), &wait) {
                        Refusal::CacheLock(report) => {
                            assert!(report.contains("could not see who holds it"), "{report}");
                        }
                        other => panic!("expected the lock refusal, got {other:?}"),
                    }
                }
            }
            fs::remove_dir_all(&dir).expect("remove own fixture");
        }
    }

    use crate::cargo_layout::support::Fixture;

    const LINK: &str = ".agents/skills/v";
    const SKILL_V: &str = "../../.cursor/skills/v";
    const SKILL_W: &str = "../../.cursor/skills/w";

    fn git_in(dir: &Path, args: &[&str]) {
        let status = Command::new("git")
            .args([
                "-c",
                "user.name=gate",
                "-c",
                "user.email=gate@example.invalid",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .current_dir(dir)
            .status()
            .expect("git");
        assert!(status.success(), "git {args:?}");
    }

    /// Two clones of one repository under `root`. Its tracked files are a
    /// package with a committed lock, two skill directories and `links`, each
    /// a (path, target) pair committed as a symlink.
    fn symlink_checkouts(root: &Path, links: &[(&str, &str)]) -> (PathBuf, PathBuf) {
        let origin = root.join("origin");
        fs::create_dir_all(origin.join("src")).expect("source directory");
        fs::write(
            origin.join("Cargo.toml"),
            "[package]\nname = \"probe\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .expect("manifest");
        fs::write(origin.join("src/lib.rs"), "pub fn f() -> u32 { 1 }\n").expect("library");
        for skill in ["v", "w"] {
            let dir = origin.join(".cursor/skills").join(skill);
            fs::create_dir_all(&dir).expect("skill directory");
            fs::write(dir.join("SKILL.md"), format!("{skill}\n")).expect("skill");
        }
        fs::create_dir_all(origin.join(".agents/skills")).expect("agent skills");
        for (link, target) in links {
            std::os::unix::fs::symlink(target, origin.join(link)).expect("link");
        }
        let lock = Command::new(crate::CARGO)
            .arg("generate-lockfile")
            .current_dir(&origin)
            .status()
            .expect("cargo generate-lockfile");
        assert!(lock.success());
        git_in(&origin, &["init", "-q"]);
        git_in(&origin, &["add", "-A"]);
        git_in(&origin, &["commit", "-q", "-m", "fixture"]);
        let mut checkouts = Vec::new();
        for name in ["first", "second"] {
            let path = root.join(name);
            let clone = Command::new("git")
                .args(["clone", "-q"])
                .arg(&origin)
                .arg(&path)
                .status()
                .expect("git clone");
            assert!(clone.success());
            checkouts.push(fs::canonicalize(&path).expect("checkout"));
        }
        let second = checkouts.pop().expect("second checkout");
        let first = checkouts.pop().expect("first checkout");
        (first, second)
    }

    /// Record `checkout`'s content as a new slot's origin, as a finished command does.
    fn record(checkout: &Path) -> Origin {
        let gate = prepare(
            checkout,
            Path::new("/unused-fresh-slot"),
            &Prior::Fresh,
            &Resolution::default(),
        )
        .expect("a new slot prepares");
        match gate.finish(checkout) {
            Some(Built::Content(origin)) => origin,
            other => panic!("expected a content origin, got {other:?}"),
        }
    }

    /// Write a minimal valid layout-v2 slot build directory for `probe` with
    /// `src/lib.rs` in `CheckDepInfo` and optional `RerunIfChanged` paths.
    fn synthetic_probe_slot(root: &Path, rerun_paths: &[&str]) -> PathBuf {
        let slot = root.join("slot");
        let fp = slot.join("debug/build/probe/0123456789abcdef/fingerprint");
        fs::create_dir_all(&fp).expect("fingerprint dir");
        let mut dep = vec![1, 0, 0, 0, 0xff, 1];
        dep.extend_from_slice(&1u32.to_le_bytes());
        dep.push(0); // PackageRootRelative
        let lib = b"src/lib.rs";
        dep.extend_from_slice(&u32::try_from(lib.len()).expect("len").to_le_bytes());
        dep.extend_from_slice(lib);
        dep.push(0); // mtime
        dep.extend_from_slice(&0u32.to_le_bytes()); // 0 env vars
        fs::write(fp.join("dep-lib-probe"), &dep).expect("dep-info");
        let mut local = vec![serde_json::json!({
            "CheckDepInfo": {
                "dep_info": "debug/build/probe/0123456789abcdef/fingerprint/dep-lib-probe",
                "fingerprint": "mtime"
            }
        })];
        if !rerun_paths.is_empty() {
            local.push(serde_json::json!({
                "RerunIfChanged": {
                    "output": "debug/build/probe/0123456789abcdef/run/stdout",
                    "paths": rerun_paths
                }
            }));
        }
        let json = serde_json::json!({ "local": local });
        fs::write(
            fp.join("lib-probe.json"),
            serde_json::to_vec(&json).expect("json"),
        )
        .expect("fingerprint json");
        slot
    }

    fn retarget(checkout: &Path, target: &str) {
        let link = checkout.join(LINK);
        fs::remove_file(&link).expect("remove link");
        std::os::unix::fs::symlink(target, &link).expect("retarget link");
    }

    /// Mtime far older than any anchor, as an old copy would carry.
    fn set_old_mtime(path: &Path) {
        let status = Command::new("touch")
            .args(["-t", "202001010000"])
            .arg(path)
            .status()
            .expect("touch");
        assert!(status.success());
    }

    fn mtime_of(path: &Path) -> u64 {
        mtime_ns(&fs::metadata(path).expect("metadata"))
    }

    /// A tracked symlink to a directory inside the checkout, unchanged, across
    /// two checkouts. When Cargo tracks that link (via `rerun-if-changed`),
    /// the directory's files reached through it are refreshed so the second
    /// checkout's copies rebuild, and the slot is shared.
    #[test]
    fn unchanged_tracked_symlink_to_a_directory_reuses_across_checkouts() {
        let root = Fixture::new("link-unchanged");
        let (first, second) = symlink_checkouts(&root.0, &[(LINK, SKILL_V)]);
        let slot = synthetic_probe_slot(&root.0, &[LINK]);
        let origin = record(&first);
        let skill = second.join(".cursor/skills/v/SKILL.md");
        set_old_mtime(&skill);
        let gate = prepare(
            &second,
            &slot,
            &Prior::Known(Built::Content(origin.clone())),
            &Resolution::default(),
        )
        .expect("an unchanged link to a directory reuses the slot");
        assert!(gate.cross);
        assert!(
            mtime_of(&skill) > origin.anchor_ns,
            "the directory's files are refreshed through the link"
        );
    }

    /// Retargeted to another directory in the same checkout: the gate cannot
    /// see what the link now reaches, so it refuses rather than trust the slot.
    #[test]
    fn retargeted_symlink_to_a_directory_refuses_within_one_checkout() {
        let root = Fixture::new("link-retarget-same");
        let (first, _second) = symlink_checkouts(&root.0, &[(LINK, SKILL_V)]);
        let slot = synthetic_probe_slot(&root.0, &[LINK]);
        let origin = record(&first);
        retarget(&first, SKILL_W);
        let refusal = prepare(
            &first,
            &slot,
            &Prior::Known(Built::Content(origin)),
            &Resolution::default(),
        )
        .err()
        .expect("a same-checkout retarget to a directory refuses");
        let Refusal::Unvouched(message) = refusal else {
            panic!("expected an unvouched refusal");
        };
        assert!(message.contains("is a symlink to a directory"), "{message}");
    }

    /// Retargeted in another checkout: when Cargo tracks the symlink, the new
    /// directory's listed files are refreshed, so the slot is shared.
    #[test]
    fn retargeted_symlink_to_a_directory_refreshes_its_files_across_checkouts() {
        let root = Fixture::new("link-retarget-cross");
        let (first, second) = symlink_checkouts(&root.0, &[(LINK, SKILL_V)]);
        let slot = synthetic_probe_slot(&root.0, &[LINK]);
        let origin = record(&first);
        retarget(&second, SKILL_W);
        let reached = second.join(".cursor/skills/w/SKILL.md");
        set_old_mtime(&reached);
        let gate = prepare(
            &second,
            &slot,
            &Prior::Known(Built::Content(origin.clone())),
            &Resolution::default(),
        )
        .expect("a retarget across checkouts reuses the slot");
        assert!(gate.cross);
        assert!(
            mtime_of(&reached) > origin.anchor_ns,
            "the retargeted directory's files are refreshed"
        );
    }

    /// A tracked symlink leaving the checkout stays a refusal.
    #[test]
    fn symlink_escaping_the_checkout_refuses() {
        let root = Fixture::new("link-escape");
        let outside = root.0.join("outside");
        fs::create_dir_all(&outside).expect("outside directory");
        fs::write(outside.join("SKILL.md"), "outside\n").expect("outside file");
        let outside_text = outside.to_str().expect("UTF-8 path");
        let (first, second) = symlink_checkouts(&root.0, &[("escape", outside_text)]);
        let slot = synthetic_probe_slot(&root.0, &["escape"]);
        let origin = record(&first);
        let refusal = prepare(
            &second,
            &slot,
            &Prior::Known(Built::Content(origin)),
            &Resolution::default(),
        )
        .err()
        .expect("a link out of the checkout refuses");
        let Refusal::Unvouched(message) = refusal else {
            panic!("expected an unvouched refusal");
        };
        assert!(message.contains("links outside the checkout"), "{message}");
        // Retargeted outside while dirty: the snapshot refuses it too.
        let elsewhere = root.0.join("elsewhere");
        fs::create_dir_all(&elsewhere).expect("second outside directory");
        fs::remove_file(first.join("escape")).expect("remove link");
        std::os::unix::fs::symlink(&elsewhere, first.join("escape")).expect("retarget");
        let message = snapshot(&first)
            .err()
            .expect("a dirty link out of the checkout refuses");
        assert!(message.contains("links outside the checkout"), "{message}");
    }

    /// A tracked symlink replaced by a real directory is refused with the
    /// precise reason, whether or not the directory holds files.
    #[test]
    fn symlink_replaced_by_a_directory_refuses_precisely() {
        let root = Fixture::new("link-typechange");
        let (first, _second) = symlink_checkouts(&root.0, &[(LINK, SKILL_V)]);
        let link = first.join(LINK);
        fs::remove_file(&link).expect("remove link");
        fs::create_dir(&link).expect("directory");
        fs::write(link.join("SKILL.md"), "copy\n").expect("copied file");
        let message = snapshot(&first)
            .err()
            .expect("a typechange to a directory refuses");
        assert!(
            message.contains(&format!(
                "{LINK} is tracked as a symlink but is a directory here"
            )),
            "{message}"
        );
        fs::remove_dir_all(&link).expect("remove copied directory");
        fs::create_dir(&link).expect("empty directory");
        let message = snapshot(&first)
            .err()
            .expect("an empty replacement refuses too");
        assert!(message.contains("is tracked as a symlink"), "{message}");
    }

    /// Deleting a tracked file in the working tree (unstaged, so `git ls-files
    /// --cached` still lists it) is ordinary checkout state: cross-checkout
    /// warm reuse succeeds and treats the deletion as changed content, while
    /// unreadable entries still refuse.
    #[test]
    fn deleted_tracked_file_reuses_warm_slot_across_checkouts() {
        use std::os::unix::fs::PermissionsExt;

        let root = Fixture::new("deleted-tracked-file");
        let (first, second) = symlink_checkouts(&root.0, &[]);
        let slot = synthetic_probe_slot(&root.0, &["config/containers.toml"]);
        let tracked = first.join("config/containers.toml");
        fs::create_dir_all(tracked.parent().expect("config dir")).expect("create config dir");
        fs::write(&tracked, "image = \"rust:1\"\n").expect("write tracked file");
        git_in(&first, &["add", "config/containers.toml"]);
        git_in(&first, &["commit", "-q", "-m", "add config"]);
        let head = String::from_utf8(
            Command::new("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(&first)
                .output()
                .expect("rev-parse")
                .stdout,
        )
        .expect("utf8")
        .trim()
        .to_owned();
        git_in(&second, &["fetch", "-q", first.to_str().expect("first")]);
        git_in(&second, &["checkout", "-q", &head]);

        let origin = record(&first);

        // Delete the tracked file in the second checkout without staging.
        fs::remove_file(second.join("config/containers.toml")).expect("delete tracked file");
        let lib = second.join("src/lib.rs");
        set_old_mtime(&lib);

        let gate = prepare(
            &second,
            &slot,
            &Prior::Known(Built::Content(origin.clone())),
            &Resolution::default(),
        )
        .expect("a deleted tracked file must not refuse cross-checkout warm reuse");
        assert!(gate.cross);
        assert!(
            gate.changed.contains("config/containers.toml"),
            "deleted path must be recorded as changed: {:?}",
            gate.changed
        );
        assert!(
            mtime_of(&lib) > origin.anchor_ns,
            "remaining local package files are refreshed"
        );

        // An unreadable tracked path (permission denied) still refuses.
        let secret_dir = second.join("config");
        fs::write(secret_dir.join("containers.toml"), "restored\n").expect("restore");
        fs::set_permissions(&secret_dir, fs::Permissions::from_mode(0o000)).expect("chmod 000");
        let refusal = prepare(
            &second,
            &slot,
            &Prior::Known(Built::Content(origin)),
            &Resolution::default(),
        );
        fs::set_permissions(&secret_dir, fs::Permissions::from_mode(0o755)).expect("chmod 755");
        let Refusal::Unvouched(message) = refusal.err().expect("permission denied must refuse")
        else {
            panic!("expected unvouched refusal");
        };
        assert!(
            message.contains("cannot read config/containers.toml"),
            "{message}"
        );
    }

    /// Two clones of a mixed repository (a root Cargo package alongside a
    /// `web/` tree), with `extra_files` committed as `(relative_path, content)`.
    fn mixed_repo_checkouts(root: &Path, extra_files: &[(&str, &str)]) -> (PathBuf, PathBuf) {
        let origin = root.join("origin");
        fs::create_dir_all(origin.join("src")).expect("src");
        fs::create_dir_all(origin.join("web")).expect("web");
        fs::write(
            origin.join("Cargo.toml"),
            "[package]\nname = \"mixed\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .expect("manifest");
        fs::write(
            origin.join("src/lib.rs"),
            "pub fn val() -> &'static str { \"v1\" }\n",
        )
        .expect("lib");
        fs::write(
            origin.join("src/main.rs"),
            "fn main() { println!(\"{}\", mixed::val()); }\n",
        )
        .expect("main");
        fs::write(
            origin.join("web/vite.config.ts"),
            "export default { port: 5173 };\n",
        )
        .expect("vite");
        fs::write(origin.join("web/svelte.config.js"), "export default {};\n").expect("svelte");
        for (rel, body) in extra_files {
            let path = origin.join(rel);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).expect("parent dir");
            }
            fs::write(&path, body).expect("extra file");
        }
        let lock = Command::new(crate::CARGO)
            .arg("generate-lockfile")
            .current_dir(&origin)
            .status()
            .expect("cargo generate-lockfile");
        assert!(lock.success());
        git_in(&origin, &["init", "-q"]);
        git_in(&origin, &["add", "-A"]);
        git_in(&origin, &["commit", "-q", "-m", "fixture"]);
        let mut checkouts = Vec::new();
        for name in ["first", "second"] {
            let path = root.join(name);
            let clone = Command::new("git")
                .args(["clone", "-q"])
                .arg(&origin)
                .arg(&path)
                .status()
                .expect("git clone");
            assert!(clone.success());
            checkouts.push(fs::canonicalize(&path).expect("checkout"));
        }
        let second = checkouts.pop().expect("second checkout");
        let first = checkouts.pop().expect("first checkout");
        (first, second)
    }

    fn run_cargo_in_slot(checkout: &Path, slot: &Path, v1_opt_out: bool) -> String {
        let mut cmd = crate::cargo_layout::support::cargo_1_100(checkout);
        cmd.args(["run", "-q"])
            .env("CARGO_BUILD_BUILD_DIR", slot)
            .env("CARGO_TARGET_DIR", checkout.join("target"));
        if v1_opt_out {
            cmd.env("__CARGO_TEMPORARY_BUILD_DIR_NEW_LAYOUT_OPT_OUT", "1");
        }
        let output = cmd.output().expect("cargo run");
        assert!(
            output.status.success(),
            "cargo run failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    /// Two clones of a package with two optional dependencies its default
    /// features leave inactive: `extdep`, a Git dependency (feature `git`),
    /// and `inactive`, a path dependency outside any workspace (feature
    /// `path`). Cargo records the first with a source in `Cargo.lock` and the
    /// second without one.
    fn inactive_dependency_checkouts(root: &Path, cargo_home: &Path) -> (PathBuf, PathBuf) {
        let ext = root.join("extdep");
        fs::create_dir_all(ext.join("src")).expect("extdep src");
        fs::write(
            ext.join("Cargo.toml"),
            "[package]\nname = \"extdep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .expect("extdep manifest");
        fs::write(ext.join("src/lib.rs"), "pub fn ext() {}\n").expect("extdep lib");
        git_in(&ext, &["init", "-q"]);
        git_in(&ext, &["add", "-A"]);
        git_in(&ext, &["commit", "-q", "-m", "extdep"]);

        let origin = root.join("origin");
        fs::create_dir_all(origin.join("src")).expect("src");
        fs::create_dir_all(origin.join("inactive/src")).expect("inactive src");
        fs::write(
            origin.join("Cargo.toml"),
            format!(
                "[package]\nname = \"gated\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
                 [dependencies]\nextdep = {{ git = \"file://{}\", optional = true }}\n\
                 inactive = {{ path = \"inactive\", optional = true }}\n\n\
                 [features]\ngit = [\"dep:extdep\"]\npath = [\"dep:inactive\"]\n",
                ext.display()
            ),
        )
        .expect("manifest");
        fs::write(
            origin.join("inactive/Cargo.toml"),
            "[package]\nname = \"inactive\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .expect("inactive manifest");
        fs::write(origin.join("inactive/src/lib.rs"), "pub fn inactive() {}\n")
            .expect("inactive lib");
        fs::write(
            origin.join("src/lib.rs"),
            "pub fn val() -> &'static str { \"v1\" }\n",
        )
        .expect("lib");
        fs::write(
            origin.join("src/main.rs"),
            "fn main() { println!(\"{}\", gated::val()); }\n",
        )
        .expect("main");
        let lock = Command::new(crate::CARGO)
            .arg("generate-lockfile")
            .current_dir(&origin)
            .env("CARGO_HOME", cargo_home)
            .status()
            .expect("cargo generate-lockfile");
        assert!(lock.success());
        let lockfile = fs::read_to_string(origin.join("Cargo.lock")).expect("lock file");
        assert!(lockfile.contains("source = \"git+"), "{lockfile}");
        git_in(&origin, &["init", "-q"]);
        git_in(&origin, &["add", "-A"]);
        git_in(&origin, &["commit", "-q", "-m", "fixture"]);
        let mut checkouts = Vec::new();
        for name in ["first", "second"] {
            let path = root.join(name);
            let clone = Command::new("git")
                .args(["clone", "-q"])
                .arg(&origin)
                .arg(&path)
                .status()
                .expect("git clone");
            assert!(clone.success());
            checkouts.push(fs::canonicalize(&path).expect("checkout"));
        }
        let second = checkouts.pop().expect("second checkout");
        let first = checkouts.pop().expect("first checkout");
        (first, second)
    }

    fn run_cargo_with(checkout: &Path, slot: &Path, args: &[&str], cargo_home: &Path) -> String {
        let mut cmd = crate::cargo_layout::support::cargo_1_100(checkout);
        cmd.args(["run", "-q"])
            .args(args)
            .env("CARGO_BUILD_BUILD_DIR", slot)
            .env("CARGO_TARGET_DIR", checkout.join("target"))
            .env("CARGO_HOME", cargo_home);
        let output = cmd.output().expect("cargo run");
        assert!(
            output.status.success(),
            "cargo run failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    /// A slot built with a feature on is reused by a checkout whose command
    /// leaves it off: the Git package it activated is in `Cargo.lock` with a
    /// source, so its unit is not this checkout's. A changed source file still
    /// rebuilds afterwards, and an inactive path dependency still refuses.
    #[test]
    fn cross_checkout_reuse_accepts_an_inactive_git_dependency_but_not_a_path_one() {
        if !crate::cargo_layout::support::toolchain_installed() {
            eprintln!("skipped: Cargo 1.100.0 is not installed");
            return;
        }
        let root = Fixture::new("inactive-dependencies");
        // Cargo keeps file:// Git sources in git/db; dropping this fixture
        // must also drop the source it populated.
        let cargo_home = root.0.join("cargo-home");
        fs::create_dir_all(&cargo_home).expect("fixture Cargo home");
        let (first, second) = inactive_dependency_checkouts(&root.0, &cargo_home);

        let git_slot = root.0.join("git-slot");
        assert_eq!(
            run_cargo_with(&first, &git_slot, &["--features", "git"], &cargo_home),
            "v1"
        );
        let origin = record(&first);
        fs::write(
            second.join("src/lib.rs"),
            "pub fn val() -> &'static str { \"v2\" }\n",
        )
        .expect("update lib");
        set_old_mtime(&second.join("src/lib.rs"));
        set_old_mtime(&second.join("src/main.rs"));

        let gate = prepare_with_cargo_home(
            &second,
            &git_slot,
            &Prior::Known(Built::Content(origin.clone())),
            &Resolution::default(),
            &cargo_home,
        )
        .expect("an inactive Git package does not refuse the slot");
        assert!(gate.cross);
        assert_eq!(
            run_cargo_with(&second, &git_slot, &[], &cargo_home),
            "v2",
            "the changed source file rebuilds after reuse"
        );

        let path_slot = root.0.join("path-slot");
        assert_eq!(
            run_cargo_with(&first, &path_slot, &["--features", "path"], &cargo_home),
            "v1"
        );
        let refusal = prepare_with_cargo_home(
            &second,
            &path_slot,
            &Prior::Known(Built::Content(origin)),
            &Resolution::default(),
            &cargo_home,
        )
        .err()
        .expect("an inactive path package still refuses");
        assert!(
            matches!(refusal, Refusal::Unvouched(ref msg)
                if msg.contains("slot unit for package `inactive` is outside this checkout's Cargo metadata")),
            "{refusal:?}"
        );
    }

    /// Regression (oxide#526): a cross-checkout build on a root Cargo package
    /// alongside a `web/` tree leaves non-Rust files' mtimes unchanged (even
    /// when they differ or appear in `origin.uncertain`), still rebuilds when
    /// a Rust source differs, and still rebuilds when a new `.rs` module is
    /// added and referenced in the second checkout.
    #[test]
    fn cross_checkout_mixed_repo_leaves_web_untouched_and_rebuilds_rust_changes() {
        if !crate::cargo_layout::support::toolchain_installed() {
            eprintln!("skipped: Cargo 1.100.0 is not installed");
            return;
        }
        let root = Fixture::new("mixed-web-untouched");
        let (first, second) = mixed_repo_checkouts(&root.0, &[]);
        let slot = root.0.join("slot");

        assert_eq!(run_cargo_in_slot(&first, &slot, false), "v1");
        let mut origin = record(&first);
        // Simulate a non-Rust file carried in `origin.uncertain`.
        origin.uncertain.insert("web/svelte.config.js".to_owned());

        // Second checkout changes both `src/lib.rs` and `web/vite.config.ts`,
        // with old mtimes on every file.
        fs::write(
            second.join("src/lib.rs"),
            "pub fn val() -> &'static str { \"v2\" }\n",
        )
        .expect("update lib");
        fs::write(
            second.join("web/vite.config.ts"),
            "export default { port: 5174 };\n",
        )
        .expect("update vite");
        let vite = second.join("web/vite.config.ts");
        let svelte = second.join("web/svelte.config.js");
        let lib = second.join("src/lib.rs");
        let main = second.join("src/main.rs");
        for path in [&vite, &svelte, &lib, &main] {
            set_old_mtime(path);
        }
        let vite_before = mtime_of(&vite);
        let svelte_before = mtime_of(&svelte);

        let gate = prepare(
            &second,
            &slot,
            &Prior::Known(Built::Content(origin.clone())),
            &Resolution::default(),
        )
        .expect("cross-checkout gate succeeds");
        assert!(gate.cross);
        assert_eq!(
            mtime_of(&vite),
            vite_before,
            "differing web/vite.config.ts must not be touched"
        );
        assert_eq!(
            mtime_of(&svelte),
            svelte_before,
            "uncertain web/svelte.config.js must not be touched"
        );
        assert!(mtime_of(&lib) > origin.anchor_ns, "src/lib.rs is refreshed");
        assert_eq!(run_cargo_in_slot(&second, &slot, false), "v2");

        // New input: add a new module `src/extra.rs` referenced from `src/lib.rs`
        // in `first` (now taking `second`'s slot), both carrying old mtimes.
        let second_origin = gate.finish(&second).expect("record second origin");
        let Built::Content(second_origin) = second_origin else {
            panic!("expected content origin");
        };
        fs::write(
            first.join("src/extra.rs"),
            "pub const MSG: &str = \"v3-new\";\n",
        )
        .expect("new module");
        fs::write(
            first.join("src/lib.rs"),
            "mod extra;\npub fn val() -> &'static str { extra::MSG }\n",
        )
        .expect("reference new module");
        let first_vite = first.join("web/vite.config.ts");
        for path in [
            first.join("src/extra.rs"),
            first.join("src/lib.rs"),
            first_vite.clone(),
        ] {
            set_old_mtime(&path);
        }
        let first_vite_before = mtime_of(&first_vite);
        let gate2 = prepare(
            &first,
            &slot,
            &Prior::Known(Built::Content(second_origin)),
            &Resolution::default(),
        )
        .expect("cross-checkout gate with new module succeeds");
        assert!(gate2.cross);
        assert_eq!(mtime_of(&first_vite), first_vite_before);
        assert_eq!(run_cargo_in_slot(&first, &slot, false), "v3-new");
    }

    /// Regression (oxide#526): a build script with `rerun-if-changed` refreshes
    /// only those paths (leaving `web/` untouched), while a build script without
    /// `rerun-if-changed` (Cargo's default `Precalculated`) still refreshes the
    /// package files.
    #[test]
    fn cross_checkout_build_script_rerun_if_changed_vs_default() {
        if !crate::cargo_layout::support::toolchain_installed() {
            eprintln!("skipped: Cargo 1.100.0 is not installed");
            return;
        }

        // Case 1: explicit `cargo::rerun-if-changed`.
        let root_explicit = Fixture::new("mixed-bs-explicit");
        let (first, second) = mixed_repo_checkouts(
            &root_explicit.0,
            &[
                ("assets/spec.txt", "spec-v1"),
                (
                    "build.rs",
                    "fn main() {\n\
                     let s = std::fs::read_to_string(\"assets/spec.txt\").unwrap();\n\
                     println!(\"cargo::rustc-env=SPEC_VAL={}\", s.trim());\n\
                     println!(\"cargo::rerun-if-changed=assets/spec.txt\");\n\
                     println!(\"cargo::rerun-if-changed=build.rs\");\n\
                     }\n",
                ),
                (
                    "src/lib.rs",
                    "pub fn val() -> &'static str { env!(\"SPEC_VAL\") }\n",
                ),
            ],
        );
        let slot = root_explicit.0.join("slot");
        assert_eq!(run_cargo_in_slot(&first, &slot, false), "spec-v1");
        let origin = record(&first);

        fs::write(second.join("assets/spec.txt"), "spec-v2").expect("update spec");
        let spec = second.join("assets/spec.txt");
        let vite = second.join("web/vite.config.ts");
        for path in [
            &spec,
            &vite,
            &second.join("build.rs"),
            &second.join("src/lib.rs"),
        ] {
            set_old_mtime(path);
        }
        let vite_before = mtime_of(&vite);

        let gate = prepare(
            &second,
            &slot,
            &Prior::Known(Built::Content(origin.clone())),
            &Resolution::default(),
        )
        .expect("explicit rerun-if-changed gate succeeds");
        assert!(gate.cross);
        assert_eq!(
            mtime_of(&vite),
            vite_before,
            "web/vite.config.ts must stay untouched when build.rs declares rerun-if-changed"
        );
        assert!(
            mtime_of(&spec) > origin.anchor_ns,
            "assets/spec.txt must be refreshed"
        );
        assert_eq!(run_cargo_in_slot(&second, &slot, false), "spec-v2");

        // Case 2: build script WITHOUT `rerun-if-changed` (Cargo's default).
        let root_default = Fixture::new("mixed-bs-default");
        let (first, second) = mixed_repo_checkouts(
            &root_default.0,
            &[
                ("assets/spec.txt", "default-v1"),
                (
                    "build.rs",
                    "fn main() {\n\
                     let s = std::fs::read_to_string(\"assets/spec.txt\").unwrap();\n\
                     println!(\"cargo::rustc-env=SPEC_VAL={}\", s.trim());\n\
                     }\n",
                ),
                (
                    "src/lib.rs",
                    "pub fn val() -> &'static str { env!(\"SPEC_VAL\") }\n",
                ),
            ],
        );
        let slot = root_default.0.join("slot");
        assert_eq!(run_cargo_in_slot(&first, &slot, false), "default-v1");
        let origin = record(&first);

        fs::write(second.join("assets/spec.txt"), "default-v2").expect("update spec");
        let spec = second.join("assets/spec.txt");
        let vite = second.join("web/vite.config.ts");
        for path in [&spec, &vite, &second.join("build.rs")] {
            set_old_mtime(path);
        }

        let gate = prepare(
            &second,
            &slot,
            &Prior::Known(Built::Content(origin.clone())),
            &Resolution::default(),
        )
        .expect("default build script gate succeeds");
        assert!(gate.cross);
        assert!(
            mtime_of(&spec) > origin.anchor_ns,
            "default build script refreshes package files"
        );
        assert!(
            mtime_of(&vite) > origin.anchor_ns,
            "default build script at root refreshes whole root package per Cargo's default"
        );
        assert_eq!(run_cargo_in_slot(&second, &slot, false), "default-v2");
    }

    /// Regression (oxide#526): a changed non-`.rs` `include_str!` target still
    /// rebuilds across checkouts while `web/` files stay untouched.
    #[test]
    fn cross_checkout_changed_include_str_non_rs_target_rebuilds() {
        if !crate::cargo_layout::support::toolchain_installed() {
            eprintln!("skipped: Cargo 1.100.0 is not installed");
            return;
        }
        let root = Fixture::new("mixed-include-str");
        let (first, second) = mixed_repo_checkouts(
            &root.0,
            &[
                ("data/message.txt", "hello-v1"),
                (
                    "src/lib.rs",
                    "pub fn val() -> &'static str { include_str!(\"../data/message.txt\").trim() }\n",
                ),
            ],
        );
        let slot = root.0.join("slot");
        assert_eq!(run_cargo_in_slot(&first, &slot, false), "hello-v1");
        let origin = record(&first);

        let data = second.join("data/message.txt");
        let vite = second.join("web/vite.config.ts");
        fs::write(&data, "hello-v2").expect("update included text");
        for path in [&data, &vite, &second.join("src/lib.rs")] {
            set_old_mtime(path);
        }
        let vite_before = mtime_of(&vite);

        let gate = prepare(
            &second,
            &slot,
            &Prior::Known(Built::Content(origin.clone())),
            &Resolution::default(),
        )
        .expect("include_str cross-checkout gate succeeds");
        assert!(gate.cross);
        assert_eq!(mtime_of(&vite), vite_before, "web/ must stay untouched");
        assert!(
            mtime_of(&data) > origin.anchor_ns,
            "included non-.rs file must be refreshed"
        );
        assert_eq!(run_cargo_in_slot(&second, &slot, false), "hello-v2");
    }

    /// Regression (oxide#526): unreadable, corrupt, empty or unmapped slot
    /// inputs refuse sharing without touching any file in the checkout.
    #[test]
    fn unreadable_slot_inputs_refuse_sharing_without_broad_touching() {
        if !crate::cargo_layout::support::toolchain_installed() {
            eprintln!("skipped: Cargo 1.100.0 is not installed");
            return;
        }
        let root = Fixture::new("mixed-unreadable-slot");
        let (first, second) = mixed_repo_checkouts(&root.0, &[]);
        let slot = root.0.join("slot");
        assert_eq!(run_cargo_in_slot(&first, &slot, false), "v1");
        let origin = record(&first);

        let vite = second.join("web/vite.config.ts");
        let lib = second.join("src/lib.rs");
        set_old_mtime(&vite);
        set_old_mtime(&lib);
        let vite_before = mtime_of(&vite);
        let lib_before = mtime_of(&lib);

        // 1. Empty slot build directory refuses without touching anything.
        let empty_slot = root.0.join("empty-slot");
        fs::create_dir_all(&empty_slot).expect("empty slot");
        assert!(prepare(
            &second,
            &empty_slot,
            &Prior::Known(Built::Content(origin.clone())),
            &Resolution::default(),
        )
        .is_err());
        assert_eq!(mtime_of(&vite), vite_before);
        assert_eq!(mtime_of(&lib), lib_before);

        // 2. Unit outside Cargo metadata refuses without touching anything.
        let ghost_fp = slot.join("debug/build/ghost-pkg/0123456789abcdef/fingerprint");
        fs::create_dir_all(&ghost_fp).expect("ghost dir");
        fs::write(ghost_fp.join("lib-ghost.json"), r#"{"local":[]}"#).expect("ghost json");
        let refusal = prepare(
            &second,
            &slot,
            &Prior::Known(Built::Content(origin.clone())),
            &Resolution::default(),
        )
        .err()
        .expect("unmapped unit must refuse");
        assert!(
            matches!(refusal, Refusal::Unvouched(ref msg) if msg.contains("ghost-pkg")),
            "{refusal:?}"
        );
        assert_eq!(mtime_of(&vite), vite_before);
        assert_eq!(mtime_of(&lib), lib_before);
        fs::remove_dir_all(slot.join("debug/build/ghost-pkg")).expect("remove ghost");

        // 3. Corrupt dep-info refuses without touching anything.
        let mut dep_file = None;
        for entry in fs::read_dir(slot.join("debug/build/mixed")).expect("mixed units") {
            let fp = entry.expect("unit").path().join("fingerprint");
            for item in fs::read_dir(&fp).expect("fp") {
                let path = item.expect("item").path();
                if path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("dep-"))
                {
                    dep_file = Some(path);
                    break;
                }
            }
        }
        let dep_file = dep_file.expect("dep-info file");
        fs::write(&dep_file, b"corrupt").expect("corrupt dep-info");
        let refusal = prepare(
            &second,
            &slot,
            &Prior::Known(Built::Content(origin.clone())),
            &Resolution::default(),
        )
        .err()
        .expect("corrupt dep-info must refuse");
        assert!(
            matches!(refusal, Refusal::Unvouched(ref msg) if msg.contains("dep-info")),
            "{refusal:?}"
        );
        assert_eq!(mtime_of(&vite), vite_before);
        assert_eq!(mtime_of(&lib), lib_before);

        // 4. Missing dep-info refuses without touching anything.
        fs::remove_file(&dep_file).expect("remove dep-info");
        assert!(prepare(
            &second,
            &slot,
            &Prior::Known(Built::Content(origin)),
            &Resolution::default(),
        )
        .is_err());
        assert_eq!(mtime_of(&vite), vite_before);
        assert_eq!(mtime_of(&lib), lib_before);
    }

    /// Regression (oxide#526): layout v1 slots (`.fingerprint/<pkg>-<hash>/`)
    /// also refresh only Cargo's real inputs and leave `web/` untouched.
    #[test]
    fn cross_checkout_layout_v1_leaves_web_untouched_and_rebuilds() {
        if !crate::cargo_layout::support::toolchain_installed() {
            eprintln!("skipped: Cargo 1.100.0 is not installed");
            return;
        }
        let root = Fixture::new("mixed-layout-v1");
        let (first, second) = mixed_repo_checkouts(&root.0, &[]);
        let slot = root.0.join("slot");

        assert_eq!(run_cargo_in_slot(&first, &slot, true), "v1");
        assert!(slot.join("debug/.fingerprint").is_dir());
        let origin = record(&first);

        fs::write(
            second.join("src/lib.rs"),
            "pub fn val() -> &'static str { \"v1-rebuilt\" }\n",
        )
        .expect("update lib");
        let vite = second.join("web/vite.config.ts");
        let lib = second.join("src/lib.rs");
        set_old_mtime(&vite);
        set_old_mtime(&lib);
        let vite_before = mtime_of(&vite);

        let gate = prepare(
            &second,
            &slot,
            &Prior::Known(Built::Content(origin.clone())),
            &Resolution::default(),
        )
        .expect("layout v1 cross-checkout gate succeeds");
        assert!(gate.cross);
        assert_eq!(mtime_of(&vite), vite_before);
        assert!(mtime_of(&lib) > origin.anchor_ns);
        assert_eq!(run_cargo_in_slot(&second, &slot, true), "v1-rebuilt");
    }

    /// Regression (oxide#534): `Gate::finish` caches `HEAD` gitlinks keyed by
    /// `before.tree`; when `HEAD` moves during Cargo, the cache is invalidated
    /// and the new `HEAD` tree (and any changed files) are recorded accurately.
    #[test]
    fn finish_invalidates_cached_head_gitlinks_when_head_changes() {
        let root = Fixture::new("finish-head-invalidation");
        let repo = root.0.join("repo");
        fs::create_dir_all(repo.join("src")).expect("create repo");
        fs::write(repo.join("src/lib.rs"), "pub fn v() -> u32 { 1 }\n").expect("write lib");
        git_in(&repo, &["init", "-b", "main"]);
        git_in(&repo, &["config", "user.email", "test@example.com"]);
        git_in(&repo, &["config", "user.name", "Test"]);
        git_in(&repo, &["add", "."]);
        git_in(&repo, &["commit", "-m", "initial"]);

        let origin = record(&repo);
        let before_tree = origin.content.tree.clone();
        let slot = root.0.join("slot");
        let gate = prepare(
            &repo,
            &slot,
            &Prior::Known(Built::Content(origin)),
            &Resolution::default(),
        )
        .expect("prepare same-checkout gate");

        // Advance HEAD while Cargo would be running.
        fs::write(repo.join("src/lib.rs"), "pub fn v() -> u32 { 2 }\n").expect("edit lib");
        git_in(&repo, &["add", "src/lib.rs"]);
        git_in(&repo, &["commit", "-m", "advance head"]);

        let Built::Content(after) = gate.finish(&repo).expect("finish records new origin") else {
            panic!("expected content origin");
        };
        assert_ne!(
            after.content.tree, before_tree,
            "finish must observe the new HEAD tree"
        );
        assert!(
            after.uncertain.contains("src/lib.rs"),
            "file changed while Cargo ran must enter uncertain"
        );
    }

    /// Regression (oxide#534): after a warm same-checkout run with parallel
    /// `prepare` and cached-head `finish`, both a back-dated same-checkout edit
    /// and a subsequent checkout switch still refresh mtimes and rebuild.
    #[test]
    fn backdated_edit_and_checkout_change_after_warm_same_checkout_run() {
        if !crate::cargo_layout::support::toolchain_installed() {
            eprintln!("skipped: Cargo 1.100.0 is not installed");
            return;
        }
        let root = Fixture::new("warm-backdated-and-switch");
        let (first, second) = mixed_repo_checkouts(&root.0, &[]);
        let slot = root.0.join("slot");

        // Cold build + warm same-checkout no-change cycle.
        assert_eq!(run_cargo_in_slot(&first, &slot, false), "v1");
        let origin1 = record(&first);
        let warm_gate = prepare(
            &first,
            &slot,
            &Prior::Known(Built::Content(origin1)),
            &Resolution::default(),
        )
        .expect("warm same-checkout prepare");
        assert!(!warm_gate.cross);
        assert_eq!(warm_gate.refreshed, 0);
        assert_eq!(run_cargo_in_slot(&first, &slot, false), "v1");
        let Built::Content(origin2) = warm_gate.finish(&first).expect("warm finish") else {
            panic!("expected content origin");
        };

        // 1. Back-dated edit in the same checkout must be refreshed and rebuilt.
        let first_lib = first.join("src/lib.rs");
        fs::write(
            &first_lib,
            "pub fn val() -> &'static str { \"backdated\" }\n",
        )
        .expect("write backdated edit");
        set_old_mtime(&first_lib);
        let edit_gate = prepare(
            &first,
            &slot,
            &Prior::Known(Built::Content(origin2.clone())),
            &Resolution::default(),
        )
        .expect("backdated edit prepare");
        assert!(!edit_gate.cross);
        assert!(edit_gate.refreshed >= 1);
        assert!(mtime_of(&first_lib) > origin2.anchor_ns);
        assert_eq!(run_cargo_in_slot(&first, &slot, false), "backdated");
        let Built::Content(origin3) = edit_gate.finish(&first).expect("edit finish") else {
            panic!("expected content origin");
        };

        // 2. Switching to a second checkout with old mtimes must refresh and rebuild.
        let second_lib = second.join("src/lib.rs");
        fs::write(
            &second_lib,
            "pub fn val() -> &'static str { \"switched\" }\n",
        )
        .expect("write second checkout");
        set_old_mtime(&second_lib);
        let switch_gate = prepare(
            &second,
            &slot,
            &Prior::Known(Built::Content(origin3.clone())),
            &Resolution::default(),
        )
        .expect("checkout switch prepare");
        assert!(switch_gate.cross);
        assert!(mtime_of(&second_lib) > origin3.anchor_ns);
        assert_eq!(run_cargo_in_slot(&second, &slot, false), "switched");
    }
}
