//! `oxide clean`: the checkout's private outputs and slot affinity.
//!
//! Owning contract: `docs/knowledge/contracts/workflow.md` (`clean`). A
//! whole-target clean is planned and removed by Oxide itself: the plan
//! enumerates every path under `<workspace>/target`, refuses top-level
//! entries Cargo does not create unless `--include-foreign` is given, and
//! the dry run prints that same plan. Removal deletes only planned paths, names
//! each one through directories held open from the target, and never follows a
//! symlink in any component, even one swapped in after planning. A package,
//! profile or doc selection is passed
//! to Cargo as before. Shared slots are never touched.

use crate::child_temp::Dir;
use crate::config::Settings;
use crate::outputs;
use crate::{apply_storage, cargo_home, cli, guidance, identity, process, store, CARGO};
use cli::Profile;
use oxide_storage::storage::ROOT_MARKER;
use std::ffi::{OsStr, OsString};
use std::fs::Metadata;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use store::{CheckoutCustody, Cleaning, Store, WaitAccounting};

/// Enumeration bounds: past either, the plan refuses instead of truncating.
const MAX_ENTRIES: usize = 1_000_000;
const MAX_DEPTH: usize = 256;

/// Whether a plan already holds the most entries it may, so recording the next
/// one would exceed the bound. Checked before that entry is recorded.
fn entry_limit_reached(entries: usize) -> bool {
    entries >= MAX_ENTRIES
}
/// Foreign names shown in one refusal.
const SHOWN: usize = 20;

/// Top-level files Cargo 1.97.1 writes in a target directory (pinned commit
/// `c980f4866`): `CACHEDIR.TAG` (`cargo-util` `paths.rs`
/// `exclude_from_backups`), `.rustc_info.json` (`util/context/mod.rs`
/// L511), `.future-incompat-report.json` (`core/compiler/future_incompat.rs`
/// L98) and `.rustdoc_fingerprint.json` (`fingerprint/rustdoc.rs` L198).
const OWNED_FILES: [&str; 4] = [
    "CACHEDIR.TAG",
    ".rustc_info.json",
    ".future-incompat-report.json",
    ".rustdoc_fingerprint.json",
];
/// Top-level directories at the same commit: `doc` and `cargo-timings`
/// (`core/compiler/layout.rs` L312-L313), `tmp` (L329), `package`
/// (`ops/cargo_package/mod.rs` L166, L220) and `.metabuild`
/// (`core/manifest.rs` L740).
const OWNED_DIRS: [&str; 5] = ["doc", "cargo-timings", "tmp", "package", ".metabuild"];
/// Entries of ONE owned member root's payload (oxide#133). A profile directory
/// such as `root/debug` holds Cargo's artifact FILES (any name: executables,
/// `.d`, `.rlib`, `.rmeta`) plus these fixed directories. This is a different
/// question from "is this an entry of the target root", which is why a payload
/// clean never classifies `deps` or an executable as foreign.
const PAYLOAD_DIRS: [&str; 5] = ["deps", "incremental", "build", ".fingerprint", "examples"];
/// Entries of a target-triple directory (`layout.rs` L243-L246 push the
/// triple onto both roots): its profile directories plus these.
const TRIPLE_FILES: [&str; 2] = ["CACHEDIR.TAG", ".rustdoc_fingerprint.json"];
const TRIPLE_DIRS: [&str; 3] = ["doc", "cargo-timings", "tmp"];
/// Every profile directory Cargo uses holds one of these lock files
/// (`layout.rs` L262-L291), except on NFS, where Oxide refuses instead.
const PROFILE_LOCKS: [&str; 2] = [".cargo-lock", ".cargo-build-lock"];

/// A whole-target clean or a selection Cargo performs.
#[derive(Debug, Default, Eq, PartialEq)]
struct Request {
    dry_run: bool,
    include_foreign: bool,
    /// `-p`, `--workspace`, `--doc`, `--profile` or `--release`.
    selected: bool,
    /// Arguments for Cargo, without `--include-foreign`.
    cargo_args: Vec<OsString>,
    /// An argument a whole-target clean does not accept.
    unsupported: Option<String>,
}

fn parse(args: &[OsString]) -> Request {
    let mut request = Request::default();
    let mut iter = args.iter();
    while let Some(argument) = iter.next() {
        let text = argument.to_str().unwrap_or_default();
        if text == "--include-foreign" {
            request.include_foreign = true;
            continue;
        }
        request.cargo_args.push(argument.clone());
        let takes_value = matches!(
            text,
            "-p" | "--package" | "--profile" | "--manifest-path" | "--color"
        );
        match text {
            "--dry-run" => request.dry_run = true,
            "-p" | "--package" | "--workspace" | "--doc" | "--release" | "-r" | "--profile" => {
                request.selected = true;
            }
            _ if text.starts_with("--package=")
                || text.starts_with("--profile=")
                || (text.starts_with("-p") && !text.starts_with("--")) =>
            {
                request.selected = true;
            }
            "--manifest-path" | "--color" | "-q" | "--quiet" | "-v" | "-vv" | "--verbose"
            | "--locked" | "--frozen" | "--offline" => {}
            _ if text.starts_with("--manifest-path=") || text.starts_with("--color=") => {}
            _ => {
                if request.unsupported.is_none() {
                    request.unsupported = Some(argument.to_string_lossy().into_owned());
                }
            }
        }
        if takes_value {
            if let Some(value) = iter.next() {
                request.cargo_args.push(value.clone());
            }
        }
    }
    request
}

/// `oxide clean`.
pub fn run(args: &[OsString]) -> Result<u8, String> {
    if args.first().is_some_and(|first| first == "--cargo-cache") {
        return cargo_home::run_cache_clean(&args[1..]);
    }
    if args.iter().any(|argument| argument == "--cargo-cache") {
        return Err(
            "--cargo-cache must come first and alone: `oxide clean --cargo-cache`".to_owned(),
        );
    }
    if args.iter().any(|argument| argument == "--slots") {
        return run_slots(args);
    }
    cli::refuse_storage_overrides(args)?;
    let request = parse(args);
    let manifest = cli::manifest_path(args);
    let workspace = identity::locate_workspace(CARGO, manifest.as_deref())?;
    if request.selected {
        if request.include_foreign {
            return Err("--include-foreign applies only to a whole-target clean; -p, --workspace, --doc, --profile and --release leave the target's other entries alone".to_owned());
        }
        if request.dry_run {
            return Err("clean --dry-run lists paths only for a whole-target clean: Cargo's -p, --workspace, --doc, --profile and --release dry run does not print every path it would remove".to_owned());
        }
        // A selected clean runs Cargo, which follows `<workspace>/target`. For
        // an owned checkout that path is a link, so the receipt and the live
        // volume identity are rechecked first: a foreign or replaced link is
        // never cleaned through. Ephemeral checkouts are unchanged.
        outputs::clean_placement(&workspace)?;
        let settings = store::settings()?;
        return run_selected(&request.cargo_args, &workspace, &settings);
    }
    if let Some(argument) = request.unsupported {
        return Err(format!(
            "clean: {argument} is not supported for a whole-target clean, which Oxide plans and removes itself (accepted: --dry-run, --include-foreign, --manifest-path, -q, -v, --color, --locked, --frozen, --offline)"
        ));
    }
    let settings = store::settings()?;
    run_whole(
        &workspace,
        request.dry_run,
        request.include_foreign,
        &settings,
    )
}

/// Flags `clean --slots` accepts. It retires slots only and leaves the target
/// alone, so a whole-target or selected clean flag is refused rather than run.
/// Returns whether `--dry-run` was given.
fn parse_slots(args: &[OsString]) -> Result<bool, String> {
    let mut dry_run = false;
    let mut iter = args.iter();
    while let Some(argument) = iter.next() {
        let text = argument.to_string_lossy();
        match text.as_ref() {
            "--slots" | "-q" | "--quiet" | "-v" | "-vv" | "--verbose" | "--locked" | "--frozen"
            | "--offline" => {}
            "--dry-run" => dry_run = true,
            // The value is read by `cli::manifest_path` and `--color`'s is
            // skipped here so it is not mistaken for an unknown argument.
            "--manifest-path" | "--color" => {
                iter.next();
            }
            _ if text.starts_with("--manifest-path=") || text.starts_with("--color=") => {}
            _ => {
                return Err(format!(
                    "clean --slots: {text} is not supported; --slots retires idle slots and leaves the target alone (accepted: --dry-run, --manifest-path, -q, -v, --color, --locked, --frozen, --offline)"
                ))
            }
        }
    }
    Ok(dry_run)
}

/// `oxide clean --slots`: retire the idle slots only this checkout has used,
/// in the internal pool and in the registered removable pool.
fn run_slots(args: &[OsString]) -> Result<u8, String> {
    let dry_run = parse_slots(args)?;
    cli::refuse_storage_overrides(args)?;
    let workspace = slot_workspace(args)?;
    let settings = store::settings()?;
    let Some(internal) = Store::open_existing_for_clean(&settings)? else {
        eprintln!("oxide: no slot pool exists; nothing to retire");
        return Ok(0);
    };
    let clean = crate::removable::retire_sole_use_slots(&internal, &workspace, dry_run)?;
    let verb = if dry_run { "would retire" } else { "retired" };
    for slot in &clean.retired {
        let size = slot_size(slot.bytes);
        println!(
            "{verb} slot {}{size}",
            slot_label(&slot.slot_id, slot.removable)
        );
    }
    for slot in &clean.kept {
        println!(
            "kept slot {}: {}",
            slot_label(&slot.slot_id, slot.removable),
            slot.reason
        );
    }
    for kept in &clean.trash_kept {
        eprintln!("oxide: trash kept: {kept}");
    }
    let (bytes, unknown) = clean.recorded_bytes();
    let unsized_note = if unknown == 0 {
        String::new()
    } else {
        format!("; {unknown} with no recorded size")
    };
    if dry_run {
        eprintln!(
            "oxide: dry run: {} slot(s) would be retired ({:.2} GiB recorded){unsized_note}; nothing was removed",
            clean.retired.len(),
            gib(bytes)
        );
    } else {
        eprintln!(
            "oxide: retired {} slot(s), freeing {:.2} GiB recorded{unsized_note}; kept {}; this checkout's affinity is unchanged",
            clean.retired.len(),
            gib(bytes),
            clean.kept.len()
        );
    }
    Ok(0)
}

/// The checkout whose slots `--slots` retires: the Cargo workspace root an
/// explicit `--manifest-path` resolves to, else the one workspace the Git
/// root's `AGENTS.md` block covers when Cargo finds no manifest from here
/// (oxide#507). That is the root a build run in the same directory records,
/// so the slots it left are the ones this retires (oxide#520). Several listed
/// workspaces refuse before the pool is opened, exactly as a build does.
fn slot_workspace(args: &[OsString]) -> Result<PathBuf, String> {
    if let Some(manifest) = cli::manifest_path(args) {
        return identity::locate_workspace(CARGO, Some(&manifest));
    }
    let cwd = std::env::current_dir()
        .map_err(|error| format!("cannot read the working directory: {error}"))?;
    let implicit = guidance::resolve_implicit_manifest(&cwd)?;
    identity::locate_workspace(CARGO, implicit.as_deref())
}

#[allow(clippy::cast_precision_loss, reason = "a size for display only")]
fn gib(bytes: u64) -> f64 {
    bytes as f64 / (1024.0 * 1024.0 * 1024.0)
}

/// A slot's ID as the report names it. Removable slot numbers are their own,
/// so a removable slot says which pool it is in.
fn slot_label(slot_id: &str, removable: bool) -> String {
    if removable {
        format!("{slot_id} (removable pool)")
    } else {
        slot_id.to_owned()
    }
}

fn slot_size(bytes: Option<u64>) -> String {
    match bytes {
        Some(bytes) => format!(" ({:.2} GiB recorded)", gib(bytes)),
        None => String::new(),
    }
}

/// One path the plan removes.
#[derive(Debug, Eq, PartialEq)]
struct Planned {
    path: PathBuf,
    dir: bool,
}

/// The target and every path under it, parents before children.
#[derive(Debug, Default)]
struct Plan {
    entries: Vec<Planned>,
    foreign: Vec<OsString>,
    files: u64,
    dirs: u64,
    bytes: u64,
    /// Paths kept in place: an owned output root, its marker and inactive
    /// roots. Nothing here is removed or followed.
    preserved: Vec<PathBuf>,
    /// The target as planned, and its device and inode, so removal can prove
    /// it still names the same directory before it deletes beneath it.
    root: PathBuf,
    root_identity: (u64, u64),
    /// Whether the target directory itself is removed. A kept root (a
    /// profile layout, or a permanent drive's owned root) is counted nowhere.
    root_removed: bool,
}

fn is_file(metadata: &Metadata) -> bool {
    metadata.file_type().is_file()
}

fn is_dir(metadata: &Metadata) -> bool {
    metadata.file_type().is_dir()
}

/// A real directory holding a regular-file Cargo lock.
fn profile_dir(path: &Path) -> bool {
    PROFILE_LOCKS.iter().any(|lock| {
        std::fs::symlink_metadata(path.join(lock)).is_ok_and(|metadata| is_file(&metadata))
    })
}

/// A real directory whose entries are profile directories (at least one)
/// and the other entries Cargo writes under a triple.
fn triple_dir(path: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(path) else {
        return false;
    };
    let mut profiles = 0;
    for entry in entries {
        let Ok(entry) = entry else { return false };
        let Ok(metadata) = std::fs::symlink_metadata(entry.path()) else {
            return false;
        };
        let name = entry.file_name();
        let name = name.to_str().unwrap_or_default();
        if is_file(&metadata) && TRIPLE_FILES.contains(&name) {
            continue;
        }
        if !is_dir(&metadata) {
            return false;
        }
        if TRIPLE_DIRS.contains(&name) {
            continue;
        }
        if !profile_dir(&entry.path()) {
            return false;
        }
        profiles += 1;
    }
    profiles > 0
}

/// Whether Cargo creates this top-level target entry. Names alone never
/// qualify a profile or triple directory: it must carry Cargo's lock file
/// structure. A symlink is never Cargo-owned. With `payload` the directory is
/// one owned member root's payload rather than a target root: Cargo's artifact
/// files are owned whatever they are called, an unknown directory is foreign
/// and a symlink is never followed.
fn cargo_owned(path: &Path, name: &OsStr, metadata: &Metadata, payload: bool) -> bool {
    let name = name.to_str().unwrap_or_default();
    if payload {
        if metadata.file_type().is_symlink() {
            return false;
        }
        if is_file(metadata) {
            return true;
        }
        return is_dir(metadata) && PAYLOAD_DIRS.contains(&name);
    }
    if is_file(metadata) {
        return OWNED_FILES.contains(&name);
    }
    if !is_dir(metadata) {
        return false;
    }
    OWNED_DIRS.contains(&name) || profile_dir(path) || triple_dir(path)
}

/// The pool directory's device and inode, resolved through symlinks, or
/// `None` when no pool exists yet.
type Protected = Option<(u64, u64)>;

/// Enumerate `target` without following symlinks or crossing a mount. An
/// unreadable directory or a bound reached refuses: the plan is complete or
/// there is none. A directory with the pool's identity refuses, whatever
/// path names the pool.
/// `keep_root` is set for a permanent drive's owned output root: the root
/// directory and its ownership marker are preserved, and only the entries
/// Cargo (or a foreign entry) created inside it are planned.
/// A path named in `preserve` is never removed. A preserved REAL DIRECTORY is
/// kept and still descended, because it holds retained owned member links (the
/// checkout's real target and a triple directory inside it) whose siblings are
/// still Cargo's payload; only a preserved link or file ends the walk.
fn plan(
    target: &Path,
    pool: Protected,
    keep_root: bool,
    preserve: &[PathBuf],
    payload: bool,
) -> Result<Option<Plan>, String> {
    let refuse_pool = |path: &Path, metadata: &Metadata| {
        if pool == Some((metadata.dev(), metadata.ino())) {
            Err(format!(
                "{} is the Oxide pool; shared slots are never cleaned",
                path.display()
            ))
        } else {
            Ok(())
        }
    };
    let root = match std::fs::symlink_metadata(target) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("cannot read {}: {error}", target.display())),
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(format!(
                "{} is a symlink; Oxide does not clean through it",
                target.display()
            ))
        }
        Ok(metadata) if !is_dir(&metadata) => {
            return Err(format!("{} is not a directory", target.display()))
        }
        Ok(metadata) => metadata,
    };
    refuse_pool(target, &root)?;
    let mut plan = Plan {
        root: target.to_path_buf(),
        root_identity: (root.dev(), root.ino()),
        ..Plan::default()
    };
    // The target itself is kept when `keep_root` says so, and also when it is
    // explicitly preserved: in the profile layout `target` is a REAL directory
    // that holds this checkout's owned member links, so a whole clean removes
    // its payload and never the directory itself.
    if keep_root || preserve.iter().any(|kept| kept == target) {
        plan.preserved.push(target.to_path_buf());
    } else {
        plan.root_removed = true;
        plan.entries.push(Planned {
            path: target.to_path_buf(),
            dir: true,
        });
    }
    let mut stack = vec![(target.to_path_buf(), 0_usize, true)];
    while let Some((dir, depth, classify)) = stack.pop() {
        let entries = std::fs::read_dir(&dir).map_err(|error| {
            format!(
                "cannot read {}: {error}; the plan would be incomplete",
                dir.display()
            )
        })?;
        for entry in entries {
            let entry = entry.map_err(|error| {
                format!(
                    "cannot read {}: {error}; the plan would be incomplete",
                    dir.display()
                )
            })?;
            let path = entry.path();
            let metadata = std::fs::symlink_metadata(&path)
                .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
            if metadata.dev() != root.dev() {
                return Err(format!(
                    "{} is on another filesystem; Oxide does not clean across a mount",
                    path.display()
                ));
            }
            if preserve.iter().any(|kept| kept == &path) {
                // An owned profile member link is Oxide's placement, never
                // Cargo's content: a whole clean keeps it and cleans the
                // root's payload instead. A preserved REAL directory is an
                // ancestor of such a link, so it stays and its remaining
                // contents are still planned rather than silently skipped.
                plan.preserved.push(path.clone());
                if is_dir(&metadata) {
                    if depth + 1 >= MAX_DEPTH {
                        return Err(format!(
                            "{} is nested deeper than {MAX_DEPTH} levels; Oxide refuses rather than remove an incomplete list",
                            path.display()
                        ));
                    }
                    stack.push((path, depth + 1, true));
                }
                continue;
            }
            if keep_root
                && depth == 0
                && (entry.file_name() == outputs::MARKER || entry.file_name() == ROOT_MARKER)
            {
                // The root's ownership marker is Oxide's, not Cargo's, and it
                // stays with the root.
                plan.preserved.push(path);
                continue;
            }
            if classify && !cargo_owned(&path, &entry.file_name(), &metadata, payload) {
                // The name is relative to the target root, so an entry below a
                // retained ancestor is named unambiguously in the refusal.
                let relative = path.strip_prefix(target).unwrap_or(&path).to_path_buf();
                plan.foreign.push(relative.into_os_string());
            }
            if entry_limit_reached(plan.entries.len()) {
                return Err(format!(
                    "{} holds more than {MAX_ENTRIES} entries; Oxide refuses rather than remove an incomplete list",
                    target.display()
                ));
            }
            if is_dir(&metadata) {
                refuse_pool(&path, &metadata)?;
                if depth + 1 >= MAX_DEPTH {
                    return Err(format!(
                        "{} is nested deeper than {MAX_DEPTH} levels; Oxide refuses rather than remove an incomplete list",
                        path.display()
                    ));
                }
                plan.dirs += 1;
                plan.entries.push(Planned {
                    path: path.clone(),
                    dir: true,
                });
                stack.push((path, depth + 1, false));
            } else {
                plan.files += 1;
                plan.bytes += metadata.len();
                plan.entries.push(Planned { path, dir: false });
            }
        }
    }
    plan.foreign.sort();
    Ok(Some(plan))
}

fn names(names: &[OsString]) -> String {
    let mut shown: Vec<String> = names
        .iter()
        .take(SHOWN)
        .map(|name| name.to_string_lossy().into_owned())
        .collect();
    if names.len() > SHOWN {
        shown.push(format!("and {} more", names.len() - SHOWN));
    }
    shown.join(", ")
}

/// The refusal both the dry run and a real clean give for foreign entries.
fn refuse_foreign(target: &Path, plan: &Plan) -> String {
    format!(
        "clean refused: {} holds {} entr{} Cargo does not create: {}. Move {} out of the target, or pass --include-foreign to remove {} too (`oxide clean --dry-run --include-foreign` lists every path)",
        target.display(),
        plan.foreign.len(),
        if plan.foreign.len() == 1 { "y" } else { "ies" },
        names(&plan.foreign),
        if plan.foreign.len() == 1 { "it" } else { "them" },
        if plan.foreign.len() == 1 { "it" } else { "them" },
    )
}

fn summary(plan: &Plan) -> String {
    format!(
        "{} files, {} directories, {} apparent",
        plan.files,
        // The walk counts the directories BENEATH the root; the root itself is
        // only a removed directory when this plan removes it.
        plan.dirs + u64::from(plan.root_removed),
        cargo_home::size(plan.bytes)
    )
}

/// Refuse a pool that lives inside the target, by path text and by real
/// path (an outside symlink can name a pool inside), and return the pool's
/// identity for the enumeration's own check.
fn protect_pool(target: &Path, pool: &Path) -> Result<Protected, String> {
    let inside = |pool: &Path| {
        Err(format!(
            "clean refused: the Oxide pool {} is inside {}; shared slots are never cleaned",
            pool.display(),
            target.display()
        ))
    };
    if pool.starts_with(target) {
        return inside(pool);
    }
    match std::fs::metadata(pool) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!(
            "clean refused: cannot resolve the Oxide pool {}: {error}",
            pool.display()
        )),
        Ok(metadata) => {
            let real = std::fs::canonicalize(pool).map_err(|error| {
                format!(
                    "clean refused: cannot resolve the Oxide pool {}: {error}",
                    pool.display()
                )
            })?;
            let real_target =
                std::fs::canonicalize(target).unwrap_or_else(|_| target.to_path_buf());
            if real.starts_with(&real_target) {
                return inside(pool);
            }
            Ok(Some((metadata.dev(), metadata.ino())))
        }
    }
}

fn checked_plan(
    target: &Path,
    pool: Protected,
    include_foreign: bool,
    keep_root: bool,
    preserve: &[PathBuf],
    payload: bool,
) -> Result<Option<Plan>, String> {
    let plan = plan(target, pool, keep_root, preserve, payload)
        .map_err(|reason| format!("clean refused: {reason}"))?;
    match plan {
        Some(plan) if !plan.foreign.is_empty() && !include_foreign => {
            Err(refuse_foreign(target, &plan))
        }
        plan => Ok(plan),
    }
}

/// Remove planned paths only, children first. Each entry is named through a
/// directory held open from the target's parent, and every parent is reached one
/// component at a time without following a link. A path that changed type or
/// device, or gained unplanned content, is left and counted, never followed.
fn remove(plan: &Plan) -> Result<(), String> {
    let held = |error: std::io::Error| {
        format!(
            "clean refused: the planned target {} cannot be held for removal ({error}); nothing was removed",
            plan.root.display()
        )
    };
    let (Some(parent_path), Some(root_name)) = (plan.root.parent(), plan.root.file_name()) else {
        return Err(held(std::io::Error::other("the target has no parent")));
    };
    let parent = Dir::open(parent_path).map_err(held)?;
    let anchor = parent.open_dir(root_name).map_err(held)?;
    if anchor.identity().map_err(held)? != plan.root_identity {
        return Err(format!(
            "clean refused: {} changed since it was planned; nothing was removed",
            plan.root.display()
        ));
    }
    let mut left = Vec::new();
    for planned in plan.entries.iter().rev() {
        if process::received_signal().is_some() {
            return Err("interrupted; the target is partly removed".to_owned());
        }
        let removed = match planned.path.strip_prefix(&plan.root) {
            Ok(relative) if relative.as_os_str().is_empty() => {
                remove_root(&parent, root_name, plan.root_identity)
            }
            Ok(relative) => remove_beneath(&anchor, relative, plan.root_identity.0, planned.dir),
            Err(_) => Err(std::io::Error::other(
                "the path is outside the planned target",
            )),
        };
        match removed {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => left.push(format!("{} ({error})", planned.path.display())),
        }
    }
    if left.is_empty() {
        return Ok(());
    }
    let count = left.len();
    left.truncate(SHOWN);
    Err(format!(
        "{count} planned path(s) were left because they changed or gained entries that were not in the plan: {}",
        left.join(", ")
    ))
}

/// Remove the target itself from its held parent, if it is still the planned
/// directory.
fn remove_root(parent: &Dir, name: &OsStr, identity: (u64, u64)) -> std::io::Result<()> {
    let entry = parent.entry(name)?;
    if !entry.dir || (entry.dev, entry.ino) != identity {
        return Err(std::io::Error::other("changed since it was planned"));
    }
    parent.remove(name, true)
}

/// Remove one planned path beneath the held target. Each parent is opened from
/// the target handle, one component at a time, so a link anywhere on the way
/// refuses instead of being followed. The entry must still have the planned
/// kind and the target's device.
fn remove_beneath(anchor: &Dir, relative: &Path, dev: u64, dir: bool) -> std::io::Result<()> {
    let mut names = Vec::new();
    for component in relative.components() {
        match component {
            Component::Normal(name) => names.push(name),
            _ => return Err(std::io::Error::other("not a plain path under the target")),
        }
    }
    let Some((name, parents)) = names.split_last() else {
        return Err(std::io::Error::other("an empty path under the target"));
    };
    let mut parent = anchor.try_clone()?;
    for component in parents {
        parent = parent.open_dir(component)?;
    }
    let entry = parent.entry(name)?;
    if entry.dir != dir || entry.dev != dev {
        return Err(std::io::Error::other("changed since it was planned"));
    }
    parent.remove(name, dir)
}

fn run_whole(
    workspace: &Path,
    dry_run: bool,
    include_foreign: bool,
    settings: &Settings,
) -> Result<u8, String> {
    // A permanent drive's owned link resolves through its receipt to the
    // selected real root; everything else keeps the real `<workspace>/target`.
    // In the profile layout `target` is real and every owned member link is
    // kept while its root's payload is cleaned instead. One derivation, used
    // before the barrier and again under it.
    let targets =
        WholeTargets::from_placement(workspace, outputs::clean_placement(workspace)?.as_ref());
    // Refusal precedes waiting, deletion and any affinity change.
    let planned = targets.plans(include_foreign, settings)?;
    if dry_run {
        if planned.is_empty() {
            eprintln!(
                "oxide: dry run: {} does not exist; nothing would be removed",
                targets.target.display()
            );
            return Ok(0);
        }
        let mut entries = 0;
        for (root, plan) in &planned {
            for path in &plan.entries {
                println!("{}", path.path.display());
            }
            entries += plan.entries.len();
            let _ = root;
        }
        let foreign = if planned.iter().all(|(_, plan)| plan.foreign.is_empty()) {
            String::new()
        } else {
            ", including foreign entries (--include-foreign)".to_owned()
        };
        let kept = targets
            .note
            .as_deref()
            .map_or_default(|kept| format!("; {kept}"));
        eprintln!(
            "oxide: dry run: a clean would remove the {entries} paths listed ({}{foreign}){kept}; nothing was removed. A clean also drops this checkout's slot affinity; slots stay",
            planned
                .iter()
                .map(|(root, plan)| format!("{}: {}", root.display(), summary(plan)))
                .collect::<Vec<_>>()
                .join("; ")
        );
        return Ok(0);
    }
    process::install_signal_handlers()?;
    let mut waits = WaitAccounting::default();
    let store = crate::removable::coordinate(Store::open_existing_for_clean(settings)?)?;
    let guard = match &store {
        Some(store) => match store.begin_clean(workspace, &mut waits)? {
            Cleaning::Guard(guard) => Some(guard),
            Cleaning::Interrupted(signal) => return Ok(process::signal_exit_code(signal)),
        },
        None => None,
    };
    // Plan again under the clean barrier: what is removed is what this plan
    // lists, from the roots the receipt selects now. The targets the plan used
    // are the ones the closing message reports.
    let outcome = store
        .as_ref()
        .map(|store| store.lock_binding(workspace))
        .transpose()
        .and_then(|_binding| {
            refuse_unknown_custody_opt(store.as_ref(), workspace)
                .and_then(|()| outputs::clean_placement(workspace))
                .and_then(|placement| {
                    let targets = WholeTargets::from_placement(workspace, placement.as_ref());
                    let planned = targets.plans(include_foreign, settings)?;
                    let mut removed = Vec::new();
                    for (root, plan) in planned {
                        remove(&plan)?;
                        removed.push((root, plan));
                    }
                    Ok((targets, removed))
                })
        });
    let (targets, planned) = match (outcome, &store, guard) {
        (Ok(done), Some(store), Some(guard)) => {
            let detached = store.finish_clean(guard, workspace)?;
            if detached > 0 {
                eprintln!(
                    "oxide: dropped this checkout's slot affinity; {detached} slot(s) kept until evicted"
                );
            }
            done
        }
        (Ok(done), _, _) => done,
        (Err(reason), Some(store), Some(guard)) => {
            store.abandon_clean(guard)?;
            return Err(reason);
        }
        (Err(reason), _, _) => return Err(reason),
    };
    let wait = waits.summary_suffix().unwrap_or_default();
    let kept = targets
        .note
        .as_deref()
        .map_or_default(|kept| format!("; {kept}"));
    if planned.is_empty() {
        eprintln!(
            "oxide: {} does not exist; nothing removed{wait}{kept}",
            targets.target.display(),
        );
    } else {
        let foreign = if planned.iter().all(|(_, plan)| plan.foreign.is_empty()) {
            String::new()
        } else {
            ", including foreign entries (--include-foreign)".to_owned()
        };
        eprintln!(
            "oxide: removed {}{foreign}{wait}{kept}",
            planned
                .iter()
                .map(|(root, plan)| format!("{} ({})", root.display(), summary(plan)))
                .collect::<Vec<_>>()
                .join("; ")
        );
    }
    Ok(0)
}

/// The roots one whole clean walks, derived once from a placement and used
/// both before and under the clean barrier.
struct WholeTargets {
    /// The real target whose payload this clean removes.
    target: PathBuf,
    /// Whether the target directory itself is kept.
    keep_root: bool,
    /// Paths the walk never removes: owned member links and the real
    /// ancestors that hold them.
    preserve: Vec<PathBuf>,
    /// Owned member roots whose payload is cleaned instead of their link.
    member_roots: Vec<PathBuf>,
    /// What stays in place, for the closing message.
    note: Option<String>,
}

impl WholeTargets {
    fn from_placement(workspace: &Path, placement: Option<&outputs::CleanPlacement>) -> Self {
        Self {
            target: placement.map_or_else(
                || workspace.join("target"),
                |place| place.target().to_path_buf(),
            ),
            keep_root: placement.is_some_and(outputs::CleanPlacement::keep_root),
            preserve: placement.map_or_default(outputs::CleanPlacement::preserved),
            member_roots: placement.map_or_default(|place| {
                place
                    .members()
                    .iter()
                    .map(|(_, root)| root.clone())
                    .collect()
            }),
            note: placement.and_then(outputs::CleanPlacement::preserved_note),
        }
    }

    /// This clean's complete plan: the target's payload and every member
    /// root's, each with the paths it keeps.
    fn plans(
        &self,
        include_foreign: bool,
        settings: &Settings,
    ) -> Result<Vec<(PathBuf, Plan)>, String> {
        whole_plans(
            &self.target,
            &self.member_roots,
            &self.preserve,
            self.keep_root,
            include_foreign,
            settings,
        )
    }
}

/// The complete plan of one whole clean before any effect: the checkout's own
/// target (with every owned member link preserved) and each owned member
/// root's payload with the root marker kept.
fn whole_plans(
    target: &Path,
    member_roots: &[PathBuf],
    preserve: &[PathBuf],
    keep_root: bool,
    include_foreign: bool,
    settings: &Settings,
) -> Result<Vec<(PathBuf, Plan)>, String> {
    let mut planned = Vec::new();
    let pool = protect_pool(target, &settings.pool)?;
    if let Some(plan) = checked_plan(target, pool, include_foreign, keep_root, preserve, false)? {
        planned.push((target.to_path_buf(), plan));
    }
    for root in member_roots {
        let pool = protect_pool(root, &settings.pool)?;
        // A member root is payload, not a target root: its `deps` and its
        // artifact files are Cargo's, not foreign entries.
        if let Some(plan) = checked_plan(root, pool, include_foreign, true, &[], true)? {
            planned.push((root.clone(), plan));
        }
    }
    Ok(planned)
}

/// `cargo clean` with a package, profile or doc selection, against the
/// private target directory and an empty private build directory, then drop
/// this checkout's slot affinity. Plain `cargo clean` would delete an
/// injected slot build directory. It waits for active commands in the
/// checkout and blocks new ones until it finishes.
fn run_selected(args: &[OsString], workspace: &Path, settings: &Settings) -> Result<u8, String> {
    protect_pool(&workspace.join("target"), &settings.pool)?;
    process::install_signal_handlers()?;
    let mut waits = WaitAccounting::default();
    let store = crate::removable::coordinate(Store::open_existing_for_clean(settings)?)?;
    let mut guard = match &store {
        Some(store) => match store.begin_clean(workspace, &mut waits)? {
            Cleaning::Guard(guard) => Some(guard),
            Cleaning::Interrupted(signal) => return Ok(process::signal_exit_code(signal)),
        },
        None => None,
    };
    // Recheck ownership, the live volume identity and writer custody now that
    // the barrier is held: an output transition may have failed or left a
    // preparation while this clean waited, and Cargo must not clean through a
    // link the protocol would refuse.
    let rechecked = store
        .as_ref()
        .map(|store| store.lock_binding(workspace))
        .transpose()
        .and_then(|_binding| {
            refuse_unknown_custody_opt(store.as_ref(), workspace)
                .and_then(|()| outputs::clean_placement(workspace).map(|_| ()))
        });
    if let Err(reason) = rechecked {
        if let (Some(store), Some(guard)) = (&store, guard.take()) {
            store.abandon_clean(guard)?;
        }
        return Err(reason);
    }
    let scratch = match private_scratch() {
        Ok(scratch) => scratch,
        Err(reason) => return Err(abandon_clean_after(store.as_ref(), guard.take(), reason)),
    };
    let mut cargo = Command::new(CARGO);
    cargo.arg("clean").args(args);
    // Clean compiles nothing; the default recipe keeps Cargo's `dev` name.
    apply_storage(
        &mut cargo,
        &scratch.join("build"),
        workspace,
        Profile::Quick,
    );
    // The clean barrier must outlive this process if Cargo does: the child
    // inherits the clean lock and runs as a recorded group whose end is
    // awaited before the barrier lifts.
    if let Some(reason) = guard
        .as_ref()
        .and_then(|guard| guard.share_with_children().err())
    {
        let _ = std::fs::remove_dir(scratch.join("build"));
        let _ = std::fs::remove_dir(&scratch);
        return Err(abandon_clean_after(store.as_ref(), guard.take(), reason));
    }
    // Set only once Cargo's group exists: until then no clean ran, so the
    // checkout keeps its slot affinity.
    let mut cargo_started = false;
    // The selected clean runs the same supervision as a leased build: the
    // pool's watchdog is polled while the recorded group runs and closure is
    // positively witnessed before the barrier lifts. The removable watchdog
    // watches for volume removal only; it is not a continuous free-space
    // sampler.
    let mut watchdog = store.as_ref().and_then(Store::watchdog);
    let status = process::spawn_group(&mut cargo).and_then(|mut group| {
        cargo_started = true;
        let recorded = match (&store, &guard) {
            (Some(store), Some(guard)) => store.clean_running(guard, group.id),
            _ => Ok(()),
        };
        // `clean` takes no budget options, so its stop object never fires;
        // the space/volume watchdog remains its only stop source.
        let mut budget_stop = process::Stop::new();
        let status = match watchdog.as_mut() {
            Some(watchdog) => process::wait_leader_watched(&mut group, watchdog, &mut budget_stop),
            None => process::wait_leader(&mut group).map(Some),
        };
        let closed = if let Some(watchdog) = watchdog.as_mut() {
            process::wait_group_empty_watched(group.id, watchdog, &mut budget_stop)
        } else {
            process::wait_group_empty(group.id);
            Some(std::time::Instant::now())
        };
        if let Some(watchdog) = watchdog.as_ref().filter(|watchdog| watchdog.stopped()) {
            crate::report_stop(
                watchdog,
                group.id,
                closed,
                &store
                    .as_ref()
                    .map_or_else(std::path::PathBuf::new, |store| store.payload.clone()),
            );
        }
        if closed.is_none() {
            return Err(format!(
                "could not confirm the Cargo clean group {} closed after a watchdog stop",
                group.id
            ));
        }
        let status = match status {
            Ok(Some(status)) => status,
            Ok(None) => {
                return Err(format!(
                    "the Cargo clean group {} was stopped by the pool watchdog",
                    group.id
                ))
            }
            Err(reason) => return Err(reason),
        };
        recorded.map(|()| status)
    });
    let _ = std::fs::remove_dir(scratch.join("build"));
    let _ = std::fs::remove_dir(&scratch);
    let detached = match (&store, guard) {
        (Some(store), Some(guard)) if cargo_started => store.finish_clean(guard, workspace)?,
        (Some(store), Some(guard)) => {
            // Cargo never started, so nothing was cleaned and affinity stays.
            store.abandon_clean(guard)?;
            0
        }
        _ => 0,
    };
    let status = status?;
    if detached > 0 {
        eprintln!(
            "oxide: dropped this checkout's slot affinity; {detached} slot(s) kept until evicted"
        );
    }
    Ok(process::exit_code(status))
}

/// Release the clean barrier after a failure before Cargo's clean ran. The
/// original reason is returned; a failed release is appended to it, so the
/// caller never loses the first failure.
fn abandon_clean_after(
    store: Option<&Store>,
    guard: Option<store::CleanGuard>,
    reason: String,
) -> String {
    match (store, guard) {
        (Some(store), Some(guard)) => match store.abandon_clean(guard) {
            Ok(()) => reason,
            Err(abandon) => format!("{reason}; {abandon}"),
        },
        _ => reason,
    }
}

/// Refuse a clean while this checkout still has unknown writer custody: a
/// lost slot whose writers were never positively closed may still write
/// through the output front door. Runs under the clean barrier, so nothing can
/// start or finish in between.
fn refuse_unknown_custody_opt(store: Option<&Store>, workspace: &Path) -> Result<(), String> {
    match store {
        Some(store) => refuse_unknown_custody(store, workspace),
        None => Ok(()),
    }
}

fn refuse_unknown_custody(store: &Store, workspace: &Path) -> Result<(), String> {
    match store.checkout_custody(workspace, 0)? {
        CheckoutCustody::Unknown(reason) => Err(format!(
            "clean refused: this checkout has unknown writer custody ({reason}); nothing was removed"
        )),
        CheckoutCustody::Clear | CheckoutCustody::Writers => Ok(()),
    }
}

fn private_scratch() -> Result<PathBuf, String> {
    let root = std::env::temp_dir();
    for attempt in 0..16_u32 {
        let path = root.join(format!("oxide-clean-{}-{attempt}", std::process::id()));
        match std::fs::DirBuilder::new().mode(0o700).create(&path) {
            Ok(()) => return Ok(path),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(format!("cannot create a private clean directory: {error}")),
        }
    }
    Err("cannot allocate a private clean directory".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn os(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    #[test]
    fn slots_takes_only_its_own_flags_and_never_the_target_flags() {
        assert_eq!(parse_slots(&os(&["--slots"])), Ok(false));
        assert_eq!(
            parse_slots(&os(&[
                "--slots",
                "--dry-run",
                "--manifest-path",
                "apps/x/Cargo.toml",
            ])),
            Ok(true)
        );
        assert_eq!(
            parse_slots(&os(&["--slots", "--color", "never", "-q"])),
            Ok(false)
        );
        for refused in [
            "--include-foreign",
            "-p",
            "--workspace",
            "--release",
            "--doc",
        ] {
            let error = parse_slots(&os(&["--slots", refused])).unwrap_err();
            assert!(error.contains(refused), "{error}");
        }
    }

    /// Regression: the plan accepted `MAX_ENTRIES` + 1 entries before refusing,
    /// because the check used `>` and ran before the entry was recorded.
    #[test]
    fn the_entry_bound_refuses_the_entry_that_would_exceed_it() {
        assert!(!entry_limit_reached(MAX_ENTRIES - 1));
        assert!(entry_limit_reached(MAX_ENTRIES));
    }

    #[test]
    fn whole_and_selected_cleans_are_told_apart() {
        let whole = parse(&os(&[
            "--dry-run",
            "--include-foreign",
            "--manifest-path",
            "a/Cargo.toml",
            "-v",
        ]));
        assert!(whole.dry_run && whole.include_foreign && !whole.selected);
        assert_eq!(whole.unsupported, None);
        assert_eq!(
            whole.cargo_args,
            os(&["--dry-run", "--manifest-path", "a/Cargo.toml", "-v"])
        );
        for selection in [
            &["-p", "app"][..],
            &["-papp"],
            &["--package=app"],
            &["--workspace"],
            &["--doc"],
            &["--release"],
            &["--profile", "dev"],
            &["--profile=dev"],
        ] {
            assert!(parse(&os(selection)).selected, "{selection:?}");
        }
        assert_eq!(
            parse(&os(&["--target", "x"])).unsupported.as_deref(),
            Some("--target")
        );
        // A value is never read as a flag.
        assert!(!parse(&os(&["--manifest-path", "--doc"])).selected);
    }

    /// A fresh directory under the scratch temp root.
    fn scratch(label: &str) -> PathBuf {
        let root = crate::test_fixture::temp_dir()
            .join(format!("oxide-clean-{label}-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        root
    }

    fn cargo_target(target: &Path) {
        std::fs::create_dir_all(target.join("custom/deps")).unwrap();
        std::fs::write(target.join("custom/.cargo-lock"), "").unwrap();
        std::fs::write(target.join("custom/deps/app"), "bin").unwrap();
        std::fs::write(target.join("CACHEDIR.TAG"), "Signature").unwrap();
        std::fs::create_dir_all(target.join("doc/app")).unwrap();
        std::fs::create_dir_all(target.join("x86_64-unknown-linux-gnu/release")).unwrap();
        std::fs::write(
            target.join("x86_64-unknown-linux-gnu/release/.cargo-lock"),
            "",
        )
        .unwrap();
        std::fs::write(target.join("x86_64-unknown-linux-gnu/CACHEDIR.TAG"), "").unwrap();
    }

    /// Regression: the summary always added one directory for the target
    /// itself, even when the plan kept it (a profile layout or a permanent
    /// drive's owned root), so the count claimed a directory that stayed.
    #[test]
    fn the_summary_counts_the_root_only_when_it_is_removed() {
        let root = scratch("summary-root");
        let target = root.join("target");
        cargo_target(&target);
        let removed = plan(&target, None, false, &[], false).unwrap().unwrap();
        assert!(removed.root_removed);
        assert_eq!(
            summary(&removed),
            format!(
                "{} files, {} directories, {} apparent",
                removed.files,
                removed.dirs + 1,
                cargo_home::size(removed.bytes)
            )
        );
        let kept = plan(&target, None, true, &[], false).unwrap().unwrap();
        assert!(!kept.root_removed);
        assert!(kept.preserved.contains(&target));
        assert_eq!(
            summary(&kept),
            format!(
                "{} files, {} directories, {} apparent",
                kept.files,
                kept.dirs,
                cargo_home::size(kept.bytes)
            )
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn cargo_entries_are_owned_and_others_are_foreign() {
        let root = scratch("classify");
        let target = root.join("target");
        cargo_target(&target);
        let clean = plan(&target, None, false, &[], false).unwrap().unwrap();
        assert!(clean.foreign.is_empty(), "{:?}", clean.foreign);
        assert_eq!(clean.entries[0].path, target);
        // A plausible name without Cargo's lock is not a profile directory;
        // neither is a symlink, a stray file or a triple holding one.
        std::fs::create_dir_all(target.join("debug")).unwrap();
        std::fs::create_dir_all(target.join("handover/bin")).unwrap();
        std::fs::write(target.join("handover/bin/tool"), "keep").unwrap();
        std::fs::write(target.join("notes.txt"), "").unwrap();
        symlink(&root, target.join("link")).unwrap();
        std::fs::create_dir_all(target.join("aarch64-apple-darwin/release")).unwrap();
        std::fs::write(target.join("aarch64-apple-darwin/release/.cargo-lock"), "").unwrap();
        std::fs::write(target.join("aarch64-apple-darwin/extra"), "").unwrap();
        let mixed = plan(&target, None, false, &[], false).unwrap().unwrap();
        assert_eq!(
            mixed.foreign,
            os(&[
                "aarch64-apple-darwin",
                "debug",
                "handover",
                "link",
                "notes.txt"
            ])
        );
        let refusal = refuse_foreign(&target, &mixed);
        assert!(
            refusal.contains("5 entries") && refusal.contains("handover"),
            "{refusal}"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn removal_deletes_the_plan_and_never_follows_a_symlink() {
        let root = scratch("remove");
        let target = root.join("target");
        cargo_target(&target);
        let outside = root.join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("sentinel"), "keep").unwrap();
        std::fs::create_dir_all(target.join("handover/nested")).unwrap();
        symlink(&outside, target.join("handover/nested/escape")).unwrap();
        assert!(checked_plan(&target, None, false, false, &[], false)
            .unwrap_err()
            .contains("handover"));
        let plan = checked_plan(&target, None, true, false, &[], false)
            .unwrap()
            .unwrap();
        assert!(plan
            .entries
            .iter()
            .any(|entry| entry.path.ends_with("escape") && !entry.dir));
        remove(&plan).unwrap();
        assert!(!target.exists());
        assert_eq!(std::fs::read(outside.join("sentinel")).unwrap(), b"keep");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_parent_swapped_for_a_link_after_planning_is_never_followed() {
        let root = scratch("swapped");
        let target = root.join("target");
        std::fs::create_dir_all(target.join("outer/inner")).unwrap();
        std::fs::write(target.join("outer/inner/artifact"), "planned").unwrap();
        let outside = root.join("outside");
        std::fs::create_dir_all(outside.join("inner")).unwrap();
        std::fs::write(outside.join("inner/artifact"), "keep").unwrap();
        let plan = checked_plan(&target, None, true, false, &[], false)
            .unwrap()
            .unwrap();
        // The planned parent is swapped for a link to a directory outside the
        // target. Removal must leave it, not delete through the link.
        std::fs::rename(target.join("outer"), root.join("outer-moved")).unwrap();
        symlink(&outside, target.join("outer")).unwrap();
        let left = remove(&plan).unwrap_err();
        assert!(left.contains("left"), "{left}");
        assert_eq!(
            std::fs::read(outside.join("inner/artifact")).unwrap(),
            b"keep"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn content_added_after_planning_is_left() {
        let root = scratch("late");
        let target = root.join("target");
        cargo_target(&target);
        let plan = checked_plan(&target, None, false, false, &[], false)
            .unwrap()
            .unwrap();
        std::fs::write(target.join("doc/late"), "new").unwrap();
        let left = remove(&plan).unwrap_err();
        assert!(left.contains("not in the plan"), "{left}");
        assert_eq!(std::fs::read(target.join("doc/late")).unwrap(), b"new");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_pool_is_refused_by_identity_through_an_outside_symlink() {
        let root = scratch("pool");
        let target = root.join("target");
        cargo_target(&target);
        let pool = target.join("shared-pool/slots");
        std::fs::create_dir_all(&pool).unwrap();
        std::fs::write(pool.join("sentinel"), "slot").unwrap();
        symlink(target.join("shared-pool"), root.join("pool-alias")).unwrap();
        let alias = std::fs::metadata(root.join("pool-alias")).unwrap();
        let identity = Some((alias.dev(), alias.ino()));
        for include_foreign in [false, true] {
            let refused =
                checked_plan(&target, identity, include_foreign, false, &[], false).unwrap_err();
            assert!(refused.contains("is the Oxide pool"), "{refused}");
        }
        let whole = std::fs::metadata(&target).unwrap();
        assert!(
            plan(&target, Some((whole.dev(), whole.ino())), false, &[], false)
                .unwrap_err()
                .contains("is the Oxide pool")
        );
        assert_eq!(std::fs::read(pool.join("sentinel")).unwrap(), b"slot");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn an_owned_output_root_keeps_itself_and_its_marker() {
        let root = scratch("owned-root");
        let owned = root.join("owned");
        cargo_target(&owned);
        std::fs::write(owned.join(crate::outputs::MARKER), b"{}").unwrap();
        std::fs::write(owned.join(ROOT_MARKER), b"{}").unwrap();
        let plan = checked_plan(&owned, None, false, true, &[], false)
            .unwrap()
            .unwrap();
        assert!(plan.foreign.is_empty(), "{:?}", plan.foreign);
        assert!(plan
            .entries
            .iter()
            .all(|entry| entry.path != owned && entry.path != owned.join(crate::outputs::MARKER)));
        assert!(plan.preserved.contains(&owned));
        remove(&plan).unwrap();
        assert!(owned.is_dir());
        assert!(owned.join(crate::outputs::MARKER).is_file());
        assert!(owned.join(ROOT_MARKER).is_file());
        assert!(!owned.join("custom").exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_symlinked_or_missing_target_is_not_cleaned_through() {
        let root = scratch("link");
        std::fs::create_dir(root.join("real")).unwrap();
        symlink(root.join("real"), root.join("target")).unwrap();
        assert!(plan(&root.join("target"), None, false, &[], false)
            .unwrap_err()
            .contains("symlink"));
        assert!(plan(&root.join("absent"), None, false, &[], false)
            .unwrap()
            .is_none());
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// One owned member root's payload: exactly what Cargo writes under a
    /// profile directory, including an artifact file with an arbitrary name.
    fn profile_payload(root: &Path) {
        std::fs::create_dir_all(root.join("deps")).unwrap();
        std::fs::write(root.join("deps/app-0123.d"), "dep").unwrap();
        std::fs::create_dir_all(root.join("incremental")).unwrap();
        std::fs::create_dir_all(root.join("build/app-0123")).unwrap();
        std::fs::create_dir_all(root.join(".fingerprint")).unwrap();
        std::fs::write(root.join(".cargo-lock"), "").unwrap();
        std::fs::write(root.join("app"), "bin").unwrap();
        std::fs::write(root.join("libapp-0123.rlib"), "rlib").unwrap();
    }

    /// oxide#133 P1: an owned member root holds PAYLOAD, not a target root, so
    /// `deps`, `incremental`, `build`, `.fingerprint` and artifact files of any
    /// name are Cargo's and never foreign entries. An unknown directory and a
    /// symlink still are, and the payload rule is not widened to target roots.
    #[test]
    fn a_profile_payload_never_calls_cargo_payload_foreign() {
        let root = scratch("payload");
        let payload = root.join("owned/debug");
        profile_payload(&payload);
        let clean = plan(&payload, None, true, &[], true).unwrap().unwrap();
        assert!(clean.foreign.is_empty(), "{:?}", clean.foreign);
        std::fs::create_dir_all(payload.join("handover")).unwrap();
        std::fs::write(payload.join("handover/tool"), "keep").unwrap();
        symlink(&root, payload.join("link")).unwrap();
        let mixed = plan(&payload, None, true, &[], true).unwrap().unwrap();
        assert_eq!(mixed.foreign, os(&["handover", "link"]));
        // The same names are NOT Cargo's at a target root.
        let as_target = plan(&payload, None, true, &[], false).unwrap().unwrap();
        assert!(
            as_target
                .foreign
                .iter()
                .any(|name| name.to_string_lossy() == "deps"),
            "{:?}",
            as_target.foreign
        );
        assert!(
            as_target
                .foreign
                .iter()
                .any(|name| name.to_string_lossy() == "app"),
            "{:?}",
            as_target.foreign
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// oxide#133 P1: in the profile layout `target` is a REAL directory. A
    /// whole clean keeps it, keeps every owned member link and the real triple
    /// directory that holds a nested link, and still plans the payload around
    /// them: preserving a directory never skips the walk inside it.
    #[test]
    fn a_real_profile_target_and_its_member_ancestors_are_kept() {
        let root = scratch("profile-target");
        let target = root.join("target");
        let owned = root.join("owned");
        profile_payload(&owned.join("debug"));
        std::fs::create_dir_all(target.join("aarch64-apple-darwin")).unwrap();
        // A real directory BESIDE the nested member link inside the kept
        // triple directory: it is still planned for removal.
        std::fs::create_dir_all(target.join("aarch64-apple-darwin/tmp")).unwrap();
        std::fs::create_dir_all(target.join("tmp")).unwrap();
        std::fs::write(target.join("CACHEDIR.TAG"), "Signature").unwrap();
        symlink(owned.join("debug"), target.join("debug")).unwrap();
        symlink(
            owned.join("debug"),
            target.join("aarch64-apple-darwin/debug"),
        )
        .unwrap();
        let preserve = vec![
            target.clone(),
            target.join("debug"),
            target.join("aarch64-apple-darwin"),
            target.join("aarch64-apple-darwin/debug"),
        ];
        let planned = plan(&target, None, false, &preserve, false)
            .unwrap()
            .unwrap();
        // The real target directory itself is never planned for removal.
        assert!(!planned.entries.iter().any(|entry| entry.path == target));
        assert!(planned.preserved.contains(&target));
        // Links and the triple ancestor are kept, but their siblings are still
        // planned, so keeping an ancestor cannot skip a clean.
        assert!(planned
            .preserved
            .contains(&target.join("aarch64-apple-darwin")));
        assert!(planned.preserved.contains(&target.join("debug")));
        assert!(planned
            .entries
            .iter()
            .any(|entry| entry.path == target.join("tmp")));
        assert!(planned
            .entries
            .iter()
            .any(|entry| entry.path == target.join("CACHEDIR.TAG")));
        assert!(planned
            .entries
            .iter()
            .any(|entry| entry.path == target.join("aarch64-apple-darwin/tmp")));
        // Removal leaves the kept target, links and ancestor in place.
        remove(&planned).unwrap();
        assert!(target.is_dir());
        assert!(std::fs::symlink_metadata(target.join("debug"))
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(target.join("aarch64-apple-darwin/debug").is_symlink());
        assert!(!target.join("tmp").exists());
        assert!(!target.join("CACHEDIR.TAG").exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// oxide#133 P1, ROOT check: descending a retained real triple directory
    /// must not quietly accept the entries BESIDE the owned member link. An
    /// unknown directory, an unknown file and a generic symlink there are
    /// foreign, so an ordinary clean refuses before any effect instead of
    /// deleting them because they sit below a kept ancestor.
    #[test]
    fn a_foreign_entry_beside_a_retained_triple_link_is_refused() {
        let root = scratch("profile-foreign");
        let target = root.join("target");
        let owned = root.join("owned");
        profile_payload(&owned.join("debug"));
        let triple = target.join("aarch64-apple-darwin");
        std::fs::create_dir_all(triple.join("tmp")).unwrap();
        symlink(owned.join("debug"), triple.join("debug")).unwrap();
        let preserve = vec![target.clone(), triple.clone(), triple.join("debug")];
        // Only the retained link and real Cargo payload: nothing foreign.
        let clean = plan(&target, None, false, &preserve, false)
            .unwrap()
            .unwrap();
        assert!(clean.foreign.is_empty(), "{:?}", clean.foreign);
        // One of each kind beside the retained link.
        std::fs::create_dir_all(triple.join("handover")).unwrap();
        std::fs::write(triple.join("handover/tool"), "keep").unwrap();
        std::fs::write(triple.join("notes.txt"), "").unwrap();
        symlink(&root, triple.join("link")).unwrap();
        let mixed = plan(&target, None, false, &preserve, false)
            .unwrap()
            .unwrap();
        assert_eq!(
            mixed.foreign,
            os(&[
                "aarch64-apple-darwin/handover",
                "aarch64-apple-darwin/link",
                "aarch64-apple-darwin/notes.txt",
            ])
        );
        // An ordinary clean refuses with every affected path named, and the
        // plan that would have removed them is never returned.
        let refused = checked_plan(&target, None, false, false, &preserve, false).unwrap_err();
        assert!(refused.contains("3 entries"), "{refused}");
        assert!(
            refused.contains("aarch64-apple-darwin/handover"),
            "{refused}"
        );
        assert!(
            refused.contains("aarch64-apple-darwin/notes.txt"),
            "{refused}"
        );
        assert!(refused.contains("--include-foreign"), "{refused}");
        // With --include-foreign the same entries ARE planned for removal, so
        // the refusal above is the real gate and not an empty plan.
        let included = checked_plan(&target, None, true, false, &preserve, false)
            .unwrap()
            .unwrap();
        for name in ["handover", "link", "notes.txt"] {
            assert!(
                included
                    .entries
                    .iter()
                    .any(|entry| entry.path == triple.join(name)),
                "{name}"
            );
        }
        std::fs::remove_dir_all(&root).unwrap();
    }
}
