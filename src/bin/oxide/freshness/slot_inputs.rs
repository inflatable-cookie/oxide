//! Cargo slot input reader for the cross-checkout freshness gate (oxide#526).
//!
//! Reads the actual file inputs Cargo fingerprinted in a warm slot's build
//! directory (both layout v1 `<profile>/.fingerprint/<pkg>-<meta>/` and layout
//! v2 `<profile>/build/<pkg>/<meta>/fingerprint/`):
//! - `CheckDepInfo` binary `dep-*` inputs for compiled workspace units;
//! - `RerunIfChanged` paths for build scripts that declared them;
//! - whole-package file lists only for packages whose build script recorded
//!   `Precalculated` (Cargo's default when no `rerun-if-changed` was emitted).
//!
//! Any missing, symlinked, unparseable, checksum-mode, oversize or unmapped
//! slot state refuses sharing so the caller builds cold or tries another slot
//! rather than falling back to a broad checkout touch.

use super::deepest_owner;
use crate::MIB;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};

/// Cargo's encoded dep-info magic header (`01 00 00 00 ff`) and format version
/// (`01`), verified across Cargo 1.95.0–1.100.0.
const DEP_INFO_HEADER: [u8; 6] = [1, 0, 0, 0, 0xff, 1];
/// `DepInfoPathType::PackageRootRelative` in Cargo's encoded dep-info.
const PATH_TYPE_PACKAGE_ROOT_RELATIVE: u8 = 0;
/// `DepInfoPathType::BuildRootRelative` (also used for absolute paths) in
/// Cargo's encoded dep-info.
const PATH_TYPE_BUILD_ROOT_RELATIVE: u8 = 1;

/// Bounds for walking one slot's build directory. Exceeding any bound refuses
/// sharing rather than truncating the input set.
const MAX_PROFILES: usize = 16;
const MAX_PACKAGES_PER_PROFILE: usize = 4_096;
const MAX_UNITS: usize = 16_384;
const MAX_FINGERPRINT_JSON_BYTES: u64 = 4 * MIB;
const MAX_DEP_INFO_BYTES: u64 = 16 * MIB;

/// Top-level subdirectories of a Cargo build directory that are never profile
/// or target-triple directories.
const NON_PROFILE_TOP_DIRS: [&str; 3] = ["doc", "tmp", "package"];

/// Resolved package directories and names from `cargo metadata`, partitioned
/// into in-checkout local packages and external dependencies (registry, Git,
/// or outside-checkout path dependencies).
pub(super) struct PackageMap {
    /// In-checkout local package name -> directory relative to `current_top`
    /// (`""` for a package at the repository root).
    pub(super) local_in_checkout: BTreeMap<String, String>,
    /// Package names of registry, Git and outside-checkout local dependencies:
    /// those the command's metadata lists, plus every sourced package the
    /// current `Cargo.lock` lists (see [`lockfile_external_packages`]), so a
    /// slot built with more features than this command still maps.
    pub(super) known_external: BTreeSet<String>,
    /// All in-checkout local package directories relative to `current_top`.
    pub(super) local_dirs: BTreeSet<String>,
    /// All in-checkout foreign (vendored registry/Git) package directories
    /// relative to `current_top`.
    pub(super) foreign_dirs: BTreeSet<String>,
}

/// Bound on the `Cargo.lock` this reader parses. Larger files refuse sharing.
const MAX_LOCKFILE_BYTES: u64 = 16 * MIB;

/// The `[[package]]` rows of a `Cargo.lock` this reader needs.
#[derive(serde::Deserialize)]
struct LockFile {
    #[serde(default)]
    package: Vec<LockPackage>,
}

#[derive(serde::Deserialize)]
struct LockPackage {
    name: String,
    /// Present for registry and Git packages; Cargo records no source for a
    /// path package.
    source: Option<String>,
}

/// Names of the packages `lockfile` records with a registry or Git source.
///
/// `cargo metadata` lists only the packages the command's own features
/// activate, while the lock records every feature's. A slot built with more
/// features holds units for packages this command never activates. Their
/// sources are not this checkout's files, so naming them here lets such a slot
/// be reused. A path package carries no source and is never named, so an
/// inactive path dependency still refuses. A lock that cannot be read,
/// parsed or bounded refuses sharing.
pub(super) fn lockfile_external_packages(lockfile: &Path) -> Result<BTreeSet<String>, String> {
    let file = fs::File::open(lockfile)
        .map_err(|error| format!("cannot read {}: {error}", lockfile.display()))?;
    let mut text = String::new();
    file.take(MAX_LOCKFILE_BYTES + 1)
        .read_to_string(&mut text)
        .map_err(|error| format!("cannot read {}: {error}", lockfile.display()))?;
    if u64::try_from(text.len()).map_or(true, |len| len > MAX_LOCKFILE_BYTES) {
        return Err(format!(
            "{} is larger than {MAX_LOCKFILE_BYTES} bytes",
            lockfile.display()
        ));
    }
    let parsed: LockFile = toml::from_str(&text)
        .map_err(|error| format!("cannot parse {}: {error}", lockfile.display()))?;
    Ok(parsed
        .package
        .into_iter()
        .filter(|package| package.source.is_some())
        .map(|package| package.name)
        .collect())
}

/// One discovered unit fingerprint directory in a slot's build directory.
struct UnitDir {
    pkg_name: String,
    fp_dir: PathBuf,
    layout_v2: bool,
}

/// Decoded file entry from Cargo's binary `EncodedDepInfo`.
#[derive(Debug, Eq, PartialEq)]
enum DepInfoPath {
    PackageRootRelative(String),
    BuildRootRelative(String),
}

/// Read the slot's compiled unit inputs and map them to repository-relative
/// paths in the current checkout.
///
/// `owned` is the checkout's Git-listed non-foreign file set (used to expand
/// `RerunIfChanged` directories and `Precalculated` whole-package build
/// scripts). Returns an error when the slot's inputs cannot be established
/// with confidence.
pub(super) fn collect_slot_inputs(
    build_dir: &Path,
    origin_checkout: &Path,
    current_checkout: &Path,
    current_top: &Path,
    packages: &PackageMap,
    owned: &[String],
) -> Result<BTreeSet<String>, String> {
    let origin_top = derive_origin_top(origin_checkout, current_checkout, current_top)?;
    let build_meta = fs::symlink_metadata(build_dir).map_err(|error| {
        format!(
            "cannot read slot build directory {}: {error}",
            build_dir.display()
        )
    })?;
    if !build_meta.file_type().is_dir() {
        return Err("the slot build directory is not a real directory".to_owned());
    }
    let canonical_build_dir = fs::canonicalize(build_dir).map_err(|error| {
        format!(
            "cannot resolve slot build directory {}: {error}",
            build_dir.display()
        )
    })?;

    let units = discover_units(build_dir)?;
    if units.is_empty() {
        return Err("the slot has no compiled Cargo unit fingerprints".to_owned());
    }

    let mut inputs = BTreeSet::new();
    let mut rerun_paths = BTreeSet::new();
    let mut whole_package_dirs = BTreeSet::new();

    for unit in &units {
        let Some(pkg_rel_dir) = packages.local_in_checkout.get(&unit.pkg_name) else {
            if packages.known_external.contains(&unit.pkg_name) {
                continue;
            }
            return Err(format!(
                "slot unit for package `{}` is outside this checkout's Cargo metadata",
                unit.pkg_name
            ));
        };
        if packages.known_external.contains(&unit.pkg_name) {
            return Err(format!(
                "package `{}` is both local and external; slot unit mapping is ambiguous",
                unit.pkg_name
            ));
        }

        inspect_local_unit(
            build_dir,
            &canonical_build_dir,
            &origin_top,
            current_top,
            &unit.pkg_name,
            pkg_rel_dir,
            &unit.fp_dir,
            unit.layout_v2.then_some(build_meta.dev()),
            &mut inputs,
            &mut rerun_paths,
            &mut whole_package_dirs,
        )?;
    }

    expand_rerun_paths(current_top, &rerun_paths, owned, &mut inputs)?;

    if !whole_package_dirs.is_empty() {
        for file in owned {
            if let Some(owner) = deepest_owner(&packages.local_dirs, &packages.foreign_dirs, file) {
                if whole_package_dirs.contains(owner) {
                    inputs.insert(file.clone());
                }
            }
        }
    }

    Ok(inputs)
}

/// Derive the origin checkout's repository top level from `origin_checkout`,
/// `current_checkout` and `current_top`. When the workspace sits in a
/// subdirectory (for example `rust/`), `origin_checkout` must end with the
/// same workspace suffix.
fn derive_origin_top(
    origin_checkout: &Path,
    current_checkout: &Path,
    current_top: &Path,
) -> Result<PathBuf, String> {
    let workspace_rel = current_checkout
        .strip_prefix(current_top)
        .map_err(|_| "current workspace is not under the repository top level".to_owned())?;
    let suffix: Vec<_> = workspace_rel.components().collect();
    if suffix.is_empty() {
        return Ok(origin_checkout.to_path_buf());
    }
    let mut origin_components: Vec<_> = origin_checkout.components().collect();
    if origin_components.len() < suffix.len()
        || origin_components[origin_components.len() - suffix.len()..] != suffix[..]
    {
        return Err(
            "the origin checkout's workspace path does not match this checkout's repository layout"
                .to_owned(),
        );
    }
    origin_components.truncate(origin_components.len() - suffix.len());
    Ok(origin_components.into_iter().collect())
}

/// Discover all unit fingerprint directories under `build_dir`, supporting
/// both Cargo layout v1 (`.fingerprint/<pkg>-<16-hex>/`) and layout v2
/// (`build/<pkg>/<16-hex>/fingerprint/`), directly or beneath a target triple.
fn discover_units(build_dir: &Path) -> Result<Vec<UnitDir>, String> {
    let profile_dirs = discover_profile_dirs(build_dir)?;
    let mut units = Vec::new();
    for profile_dir in profile_dirs {
        collect_profile_units(&profile_dir, &mut units)?;
    }
    Ok(units)
}

fn discover_profile_dirs(build_dir: &Path) -> Result<Vec<PathBuf>, String> {
    let mut profiles = Vec::new();
    let entries = fs::read_dir(build_dir).map_err(|error| {
        format!(
            "cannot list slot build directory {}: {error}",
            build_dir.display()
        )
    })?;
    for entry in entries {
        let entry = entry.map_err(|error| format!("cannot read slot build entry: {error}"))?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)
            .map_err(|error| format!("cannot stat {}: {error}", path.display()))?;
        if meta.file_type().is_symlink() {
            return Err(format!(
                "slot build directory contains symlink {}",
                path.display()
            ));
        }
        if !meta.file_type().is_dir() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            return Err("slot build directory contains a non-UTF-8 directory name".to_owned());
        };
        if NON_PROFILE_TOP_DIRS.contains(&name.as_str()) {
            continue;
        }
        if is_profile_dir(&path)? {
            push_profile(&mut profiles, path)?;
        } else {
            // Potential target-triple directory (`<triple>/<profile>`).
            let sub_entries = fs::read_dir(&path)
                .map_err(|error| format!("cannot list {}: {error}", path.display()))?;
            for sub in sub_entries {
                let sub = sub.map_err(|error| format!("cannot read slot entry: {error}"))?;
                let sub_path = sub.path();
                let sub_meta = fs::symlink_metadata(&sub_path)
                    .map_err(|error| format!("cannot stat {}: {error}", sub_path.display()))?;
                if sub_meta.file_type().is_symlink() {
                    return Err(format!(
                        "slot build directory contains symlink {}",
                        sub_path.display()
                    ));
                }
                if sub_meta.file_type().is_dir() && is_profile_dir(&sub_path)? {
                    push_profile(&mut profiles, sub_path)?;
                }
            }
        }
    }
    Ok(profiles)
}

fn push_profile(profiles: &mut Vec<PathBuf>, path: PathBuf) -> Result<(), String> {
    if profiles.len() >= MAX_PROFILES {
        return Err(format!(
            "slot has more than {MAX_PROFILES} profile directories"
        ));
    }
    profiles.push(path);
    Ok(())
}

/// Whether `dir` holds any Cargo profile layout directory (`.fingerprint`,
/// `build`, `deps` or `incremental`). A symlink at any of those names refuses.
fn is_profile_dir(dir: &Path) -> Result<bool, String> {
    for marker in [".fingerprint", "build", "deps", "incremental"] {
        let candidate = dir.join(marker);
        match fs::symlink_metadata(&candidate) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(format!(
                    "slot profile directory contains symlink {}",
                    candidate.display()
                ));
            }
            Ok(meta) if meta.file_type().is_dir() => return Ok(true),
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!("cannot stat {}: {error}", candidate.display()));
            }
        }
    }
    Ok(false)
}

fn collect_profile_units(profile_dir: &Path, units: &mut Vec<UnitDir>) -> Result<(), String> {
    let v1_fp = profile_dir.join(".fingerprint");
    let has_v1 = match fs::symlink_metadata(&v1_fp) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(format!(
                "slot .fingerprint directory is a symlink: {}",
                v1_fp.display()
            ));
        }
        Ok(meta) if meta.file_type().is_dir() => {
            collect_v1_units(&v1_fp, units)?;
            true
        }
        Ok(_) => return Err(format!("{} is not a directory", v1_fp.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => return Err(format!("cannot stat {}: {error}", v1_fp.display())),
    };

    let build = profile_dir.join("build");
    match fs::symlink_metadata(&build) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(format!(
                "slot build directory is a symlink: {}",
                build.display()
            ));
        }
        Ok(meta) if meta.file_type().is_dir() => {
            // In layout v1, `<profile>/build/` holds build-script output dirs
            // (`<pkg>-<16-hex>/`), not v2 unit dirs (`<pkg>/<16-hex>/fingerprint/`).
            // Scan `build/` as v2 when the profile has no `.fingerprint/` or
            // already holds v2 units.
            if !has_v1 || crate::cargo_layout::holds_v2_build(profile_dir) {
                collect_v2_units(&build, units)?;
            }
        }
        Ok(_) => return Err(format!("{} is not a directory", build.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("cannot stat {}: {error}", build.display())),
    }

    Ok(())
}

fn collect_v1_units(fp_root: &Path, units: &mut Vec<UnitDir>) -> Result<(), String> {
    let entries = fs::read_dir(fp_root)
        .map_err(|error| format!("cannot list {}: {error}", fp_root.display()))?;
    for entry in entries {
        let entry = entry.map_err(|error| format!("cannot read .fingerprint entry: {error}"))?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)
            .map_err(|error| format!("cannot stat {}: {error}", path.display()))?;
        if !meta.file_type().is_dir() {
            return Err(format!(
                "unexpected non-directory entry in .fingerprint: {}",
                path.display()
            ));
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            return Err("non-UTF-8 unit directory in .fingerprint".to_owned());
        };
        let Some(pkg_name) = parse_v1_unit_dir_name(&name) else {
            return Err(format!(
                "unexpected unit directory name `{name}` in .fingerprint"
            ));
        };
        push_unit(
            units,
            UnitDir {
                pkg_name: pkg_name.to_owned(),
                fp_dir: path,
                layout_v2: false,
            },
        )?;
    }
    Ok(())
}

fn collect_v2_units(build_root: &Path, units: &mut Vec<UnitDir>) -> Result<(), String> {
    let packages = fs::read_dir(build_root)
        .map_err(|error| format!("cannot list {}: {error}", build_root.display()))?;
    let mut package_count = 0usize;
    for pkg_entry in packages {
        let pkg_entry = pkg_entry.map_err(|error| format!("cannot read build entry: {error}"))?;
        let pkg_path = pkg_entry.path();
        let pkg_meta = fs::symlink_metadata(&pkg_path)
            .map_err(|error| format!("cannot stat {}: {error}", pkg_path.display()))?;
        if !pkg_meta.file_type().is_dir() {
            return Err(format!(
                "unexpected non-directory entry in v2 build/: {}",
                pkg_path.display()
            ));
        }
        package_count += 1;
        if package_count > MAX_PACKAGES_PER_PROFILE {
            return Err(format!(
                "slot profile has more than {MAX_PACKAGES_PER_PROFILE} packages"
            ));
        }
        let Some(pkg_name) = pkg_entry.file_name().to_str().map(str::to_owned) else {
            return Err("non-UTF-8 package directory in v2 build/".to_owned());
        };
        let unit_entries = fs::read_dir(&pkg_path)
            .map_err(|error| format!("cannot list {}: {error}", pkg_path.display()))?;
        for unit_entry in unit_entries {
            let unit_entry =
                unit_entry.map_err(|error| format!("cannot read unit entry: {error}"))?;
            let unit_path = unit_entry.path();
            let unit_meta = fs::symlink_metadata(&unit_path)
                .map_err(|error| format!("cannot stat {}: {error}", unit_path.display()))?;
            if !unit_meta.file_type().is_dir() {
                return Err(format!(
                    "unexpected non-directory entry in v2 package dir: {}",
                    unit_path.display()
                ));
            }
            let Some(hash_name) = unit_entry.file_name().to_str().map(str::to_owned) else {
                return Err("non-UTF-8 unit hash directory in v2 build/".to_owned());
            };
            if !is_unit_hash(&hash_name) {
                return Err(format!(
                    "unexpected v2 unit directory `{hash_name}` under package `{pkg_name}`"
                ));
            }
            let fp_dir = unit_path.join("fingerprint");
            match fs::symlink_metadata(&fp_dir) {
                Ok(fp_meta) if fp_meta.file_type().is_dir() => {
                    push_unit(
                        units,
                        UnitDir {
                            pkg_name: pkg_name.clone(),
                            fp_dir,
                            layout_v2: true,
                        },
                    )?;
                }
                Ok(_) => {
                    return Err(format!(
                        "unit `{pkg_name}/{hash_name}` fingerprint is not a real directory"
                    ));
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    // Cargo 1.100.0 creates `<pkg>/<16-hex>/out/` (empty, with
                    // no `fingerprint/`) for non-fingerprinted units such as
                    // doctests during `cargo test --no-run`. Skip only when
                    // the unit directory holds no artifacts at all; otherwise
                    // refuse.
                    if is_empty_v2_unit_stub(&unit_path)? {
                        continue;
                    }
                    return Err(format!(
                        "unit `{pkg_name}/{hash_name}` has artifacts without a fingerprint directory"
                    ));
                }
                Err(error) => {
                    return Err(format!(
                        "unit `{pkg_name}/{hash_name}` is missing a readable fingerprint directory: {error}"
                    ));
                }
            }
        }
    }
    Ok(())
}

fn push_unit(units: &mut Vec<UnitDir>, unit: UnitDir) -> Result<(), String> {
    if units.len() >= MAX_UNITS {
        return Err(format!("slot has more than {MAX_UNITS} compiled units"));
    }
    units.push(unit);
    Ok(())
}

/// Whether a layout-v2 `<pkg>/<16-hex>/` directory without `fingerprint/` is
/// just an empty stub (empty, or containing only an empty `out/` directory)
/// with no compiled artifacts.
fn is_empty_v2_unit_stub(unit_path: &Path) -> Result<bool, String> {
    let entries = fs::read_dir(unit_path)
        .map_err(|error| format!("cannot list {}: {error}", unit_path.display()))?;
    for entry in entries {
        let entry = entry.map_err(|error| format!("cannot read unit entry: {error}"))?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)
            .map_err(|error| format!("cannot stat {}: {error}", path.display()))?;
        if entry.file_name() != "out" || !meta.file_type().is_dir() {
            return Ok(false);
        }
        let mut out_entries = fs::read_dir(&path)
            .map_err(|error| format!("cannot list {}: {error}", path.display()))?;
        if out_entries.next().is_some() {
            return Ok(false);
        }
    }
    Ok(true)
}

fn is_unit_hash(name: &str) -> bool {
    name.len() == 16 && name.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn parse_v1_unit_dir_name(name: &str) -> Option<&str> {
    let (pkg, hash) = name.rsplit_once('-')?;
    if !pkg.is_empty() && is_unit_hash(hash) {
        Some(pkg)
    } else {
        None
    }
}

/// Inspect every `*.json` fingerprint in one local unit's fingerprint directory.
#[allow(
    clippy::too_many_arguments,
    reason = "Internal walker keeps explicit path roots and output accumulators"
)]
fn inspect_local_unit(
    build_dir: &Path,
    canonical_build_dir: &Path,
    origin_top: &Path,
    current_top: &Path,
    pkg_name: &str,
    pkg_rel_dir: &str,
    fp_dir: &Path,
    preserve_on_device: Option<u64>,
    inputs: &mut BTreeSet<String>,
    rerun_paths: &mut BTreeSet<String>,
    whole_package_dirs: &mut BTreeSet<String>,
) -> Result<(), String> {
    let entries = fs::read_dir(fp_dir)
        .map_err(|error| format!("cannot list {}: {error}", fp_dir.display()))?;
    let mut json_count = 0usize;
    for entry in entries {
        let entry = entry.map_err(|error| format!("cannot read fingerprint entry: {error}"))?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)
            .map_err(|error| format!("cannot stat {}: {error}", path.display()))?;
        if meta.file_type().is_symlink() {
            return Err(format!(
                "unit fingerprint directory contains symlink {}",
                path.display()
            ));
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            return Err("non-UTF-8 file in unit fingerprint directory".to_owned());
        };
        if !Path::new(&name)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
        {
            continue;
        }
        if !meta.file_type().is_file() {
            return Err(format!("{} is not a regular file", path.display()));
        }
        json_count += 1;
        let bytes = read_bounded_file(
            &path,
            &meta,
            MAX_FINGERPRINT_JSON_BYTES,
            preserve_on_device == Some(meta.dev()),
        )?;
        let json: serde_json::Value = serde_json::from_slice(&bytes)
            .map_err(|error| format!("invalid fingerprint JSON {}: {error}", path.display()))?;
        let locals = json
            .get("local")
            .and_then(serde_json::Value::as_array)
            .ok_or_else(|| format!("fingerprint {} lacks a `local` array", path.display()))?;
        for local in locals {
            parse_local_fingerprint(
                build_dir,
                canonical_build_dir,
                origin_top,
                current_top,
                pkg_name,
                pkg_rel_dir,
                preserve_on_device.map(|dev| (fp_dir, dev)),
                local,
                inputs,
                rerun_paths,
                whole_package_dirs,
            )?;
        }
    }
    if json_count == 0 {
        return Err(format!(
            "unit fingerprint directory {} contains no JSON fingerprint",
            fp_dir.display()
        ));
    }
    Ok(())
}

#[allow(
    clippy::too_many_arguments,
    reason = "Internal fingerprint dispatch keeps explicit roots and accumulators"
)]
fn parse_local_fingerprint(
    build_dir: &Path,
    canonical_build_dir: &Path,
    origin_top: &Path,
    current_top: &Path,
    pkg_name: &str,
    pkg_rel_dir: &str,
    preserve_in: Option<(&Path, u64)>,
    local: &serde_json::Value,
    inputs: &mut BTreeSet<String>,
    rerun_paths: &mut BTreeSet<String>,
    whole_package_dirs: &mut BTreeSet<String>,
) -> Result<(), String> {
    let map = local
        .as_object()
        .filter(|object| object.len() == 1)
        .ok_or_else(|| format!("unrecognized local fingerprint entry for `{pkg_name}`"))?;
    let (variant, value) = map.iter().next().expect("checked len == 1");
    match variant.as_str() {
        "CheckDepInfo" => {
            parse_check_dep_info(
                build_dir,
                canonical_build_dir,
                origin_top,
                current_top,
                pkg_name,
                pkg_rel_dir,
                preserve_in,
                value,
                inputs,
            )?;
        }
        "RerunIfChanged" => {
            parse_rerun_if_changed(
                canonical_build_dir,
                origin_top,
                current_top,
                pkg_name,
                pkg_rel_dir,
                value,
                rerun_paths,
            )?;
        }
        "RerunIfEnvChanged" => {}
        "Precalculated" => {
            whole_package_dirs.insert(pkg_rel_dir.to_owned());
        }
        other => {
            return Err(format!(
                "unsupported Cargo local fingerprint variant `{other}` for `{pkg_name}`"
            ));
        }
    }
    Ok(())
}

#[allow(
    clippy::too_many_arguments,
    reason = "Internal dep-info parser keeps explicit path roots"
)]
fn parse_check_dep_info(
    build_dir: &Path,
    canonical_build_dir: &Path,
    origin_top: &Path,
    current_top: &Path,
    pkg_name: &str,
    pkg_rel_dir: &str,
    preserve_in: Option<(&Path, u64)>,
    value: &serde_json::Value,
    inputs: &mut BTreeSet<String>,
) -> Result<(), String> {
    let dep_rel = value
        .get("dep_info")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| format!("CheckDepInfo for `{pkg_name}` lacks `dep_info` path"))?;
    if !is_safe_relative_subpath(dep_rel) {
        return Err(format!(
            "CheckDepInfo for `{pkg_name}` has an unsafe dep-info path `{dep_rel}`"
        ));
    }
    // Cargo 1.100.0 writes `"fingerprint": "mtime"`; Cargo 1.95–1.99 writes
    // `"checksum": false`. Checksum-based freshness is not mtime-driven.
    if let Some(mode) = value.get("fingerprint").and_then(serde_json::Value::as_str) {
        if mode != "mtime" {
            return Err(format!(
                "CheckDepInfo for `{pkg_name}` uses `{mode}` freshness instead of mtime"
            ));
        }
    }
    if value
        .get("checksum")
        .and_then(serde_json::Value::as_bool)
        .is_some_and(|checksum| checksum)
    {
        return Err(format!(
            "CheckDepInfo for `{pkg_name}` uses checksum freshness instead of mtime"
        ));
    }

    let dep_path = build_dir.join(dep_rel);
    let dep_meta = fs::symlink_metadata(&dep_path)
        .map_err(|error| format!("cannot read dep-info for `{pkg_name}` ({dep_rel}): {error}"))?;
    if !dep_meta.file_type().is_file() {
        return Err(format!(
            "dep-info for `{pkg_name}` ({dep_rel}) is not a regular file"
        ));
    }
    let preserve_atime = preserve_in
        .is_some_and(|(fp_dir, dev)| dep_path.parent() == Some(fp_dir) && dep_meta.dev() == dev);
    let bytes = read_bounded_file(&dep_path, &dep_meta, MAX_DEP_INFO_BYTES, preserve_atime)?;
    let decoded = decode_dep_info(&bytes)
        .map_err(|error| format!("cannot decode dep-info for `{pkg_name}` ({dep_rel}): {error}"))?;

    let mut has_relative_checkout_input = false;
    let mut has_origin_abs_input = false;

    for entry in decoded {
        match entry {
            DepInfoPath::PackageRootRelative(rel) => {
                if let Some(mapped) = join_package_relative(pkg_rel_dir, &rel) {
                    inputs.insert(mapped);
                    has_relative_checkout_input = true;
                }
            }
            DepInfoPath::BuildRootRelative(raw) => {
                let path = Path::new(&raw);
                if !path.is_absolute() {
                    // Generated file inside `build_dir` (e.g. `OUT_DIR`).
                    continue;
                }
                match map_absolute_path(path, origin_top, current_top, canonical_build_dir)? {
                    MappedAbs::OriginCheckout(mapped) => {
                        inputs.insert(mapped);
                        has_origin_abs_input = true;
                    }
                    MappedAbs::CurrentCheckout(mapped) => {
                        inputs.insert(mapped);
                        has_relative_checkout_input = true;
                    }
                    MappedAbs::OutsideOrSlot => {}
                }
            }
        }
    }

    if has_origin_abs_input && !has_relative_checkout_input {
        return Err(format!(
            "unit `{pkg_name}` tracks only origin-checkout absolute paths and cannot be invalidated across checkouts"
        ));
    }

    Ok(())
}

fn parse_rerun_if_changed(
    canonical_build_dir: &Path,
    origin_top: &Path,
    current_top: &Path,
    pkg_name: &str,
    pkg_rel_dir: &str,
    value: &serde_json::Value,
    rerun_paths: &mut BTreeSet<String>,
) -> Result<(), String> {
    let paths = value
        .get("paths")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| format!("RerunIfChanged for `{pkg_name}` lacks `paths`"))?;

    let mut has_relative_input = false;
    let mut has_origin_abs_input = false;

    for item in paths {
        let raw = item
            .as_str()
            .ok_or_else(|| format!("RerunIfChanged for `{pkg_name}` has a non-string path"))?;
        let path = Path::new(raw);
        if path.is_absolute() {
            match map_absolute_path(path, origin_top, current_top, canonical_build_dir)? {
                MappedAbs::OriginCheckout(mapped) => {
                    rerun_paths.insert(mapped);
                    has_origin_abs_input = true;
                }
                MappedAbs::CurrentCheckout(mapped) => {
                    rerun_paths.insert(mapped);
                    has_relative_input = true;
                }
                MappedAbs::OutsideOrSlot => {}
            }
        } else if let Some(mapped) = join_package_relative(pkg_rel_dir, raw) {
            rerun_paths.insert(mapped);
            has_relative_input = true;
        }
    }

    if has_origin_abs_input && !has_relative_input {
        return Err(format!(
            "build script for `{pkg_name}` tracks only origin-checkout absolute paths and cannot be invalidated across checkouts"
        ));
    }

    Ok(())
}

/// Expand `RerunIfChanged` paths into concrete repository-relative file paths.
/// A file path is inserted directly; a directory (or symlink to a directory
/// inside `current_top`) expands to every Git-listed owned file beneath it.
fn expand_rerun_paths(
    current_top: &Path,
    rerun_paths: &BTreeSet<String>,
    owned: &[String],
    inputs: &mut BTreeSet<String>,
) -> Result<(), String> {
    for path in rerun_paths {
        if path.is_empty() {
            inputs.extend(owned.iter().cloned());
            continue;
        }
        let full = current_top.join(path);
        match fs::symlink_metadata(&full) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("cannot read {path}: {error}")),
            Ok(meta) if meta.file_type().is_symlink() => match fs::canonicalize(&full) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(format!("cannot resolve {path}: {error}")),
                Ok(target) if !target.starts_with(current_top) => {
                    return Err(format!("{path} links outside the checkout"));
                }
                Ok(target) if target.is_dir() => {
                    let rel = target
                        .strip_prefix(current_top)
                        .map_err(|_| format!("{path} links outside the checkout"))?;
                    let rel = rel
                        .to_str()
                        .ok_or_else(|| format!("{} is not UTF-8", target.display()))?;
                    extend_under_dir(owned, rel, inputs);
                }
                Ok(_) => {
                    inputs.insert(path.clone());
                }
            },
            Ok(meta) if meta.file_type().is_dir() => {
                extend_under_dir(owned, path, inputs);
            }
            Ok(_) => {
                inputs.insert(path.clone());
            }
        }
    }
    Ok(())
}

fn extend_under_dir(owned: &[String], dir: &str, inputs: &mut BTreeSet<String>) {
    if dir.is_empty() {
        inputs.extend(owned.iter().cloned());
        return;
    }
    let prefix = Path::new(dir);
    for file in owned {
        if Path::new(file).starts_with(prefix) {
            inputs.insert(file.clone());
        }
    }
}

/// Decode Cargo's binary `EncodedDepInfo` (verified on Cargo 1.95.0–1.100.0).
/// Refuses checksum entries, unknown path types, truncated streams or trailing
/// bytes.
fn decode_dep_info(bytes: &[u8]) -> Result<Vec<DepInfoPath>, String> {
    if bytes.len() < DEP_INFO_HEADER.len() || bytes[..DEP_INFO_HEADER.len()] != DEP_INFO_HEADER {
        return Err("unrecognized encoded dep-info header".to_owned());
    }
    let mut cursor = DEP_INFO_HEADER.len();
    let files_len = read_u32(bytes, &mut cursor)? as usize;
    let mut files = Vec::with_capacity(files_len.min(1024));
    for _ in 0..files_len {
        let path_type = read_u8(bytes, &mut cursor)?;
        let path_len = read_u32(bytes, &mut cursor)? as usize;
        let path_bytes = read_slice(bytes, &mut cursor, path_len)?;
        let path = std::str::from_utf8(path_bytes)
            .map_err(|_| "dep-info contains a non-UTF-8 path".to_owned())?
            .to_owned();
        let checksum_tag = read_u8(bytes, &mut cursor)?;
        if checksum_tag != 0 {
            return Err("dep-info uses checksums instead of mtime".to_owned());
        }
        match path_type {
            PATH_TYPE_PACKAGE_ROOT_RELATIVE => files.push(DepInfoPath::PackageRootRelative(path)),
            PATH_TYPE_BUILD_ROOT_RELATIVE => files.push(DepInfoPath::BuildRootRelative(path)),
            other => return Err(format!("unsupported dep-info path type {other}")),
        }
    }
    let env_len = read_u32(bytes, &mut cursor)? as usize;
    for _ in 0..env_len {
        let key_len = read_u32(bytes, &mut cursor)? as usize;
        let _ = read_slice(bytes, &mut cursor, key_len)?;
        let val_tag = read_u8(bytes, &mut cursor)?;
        match val_tag {
            0 => {}
            1 => {
                let val_len = read_u32(bytes, &mut cursor)? as usize;
                let _ = read_slice(bytes, &mut cursor, val_len)?;
            }
            other => return Err(format!("invalid dep-info env tag {other}")),
        }
    }
    if cursor != bytes.len() {
        return Err("unexpected trailing bytes in dep-info".to_owned());
    }
    Ok(files)
}

fn read_u8(bytes: &[u8], cursor: &mut usize) -> Result<u8, String> {
    let byte = *bytes
        .get(*cursor)
        .ok_or_else(|| "truncated dep-info".to_owned())?;
    *cursor += 1;
    Ok(byte)
}

fn read_u32(bytes: &[u8], cursor: &mut usize) -> Result<u32, String> {
    let slice = read_slice(bytes, cursor, 4)?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn read_slice<'a>(bytes: &'a [u8], cursor: &mut usize, len: usize) -> Result<&'a [u8], String> {
    let end = cursor
        .checked_add(len)
        .ok_or_else(|| "dep-info length overflow".to_owned())?;
    let slice = bytes
        .get(*cursor..end)
        .ok_or_else(|| "truncated dep-info".to_owned())?;
    *cursor = end;
    Ok(slice)
}

fn read_bounded_file(
    path: &Path,
    before: &fs::Metadata,
    limit: u64,
    preserve_atime: bool,
) -> Result<Vec<u8>, String> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|error| format!("cannot open {}: {error}", path.display()))?;
    let opened = file
        .metadata()
        .map_err(|error| format!("cannot stat {}: {error}", path.display()))?;
    if !opened.is_file() || opened.dev() != before.dev() || opened.ino() != before.ino() {
        return Err(format!("{} changed during the gate read", path.display()));
    }
    let mut bytes = Vec::new();
    let read = (&file).take(limit + 1).read_to_end(&mut bytes);
    // The gate runs under the slot hold. Its own reads must not count as use
    // by Cargo, including when the fingerprint fails to parse.
    if preserve_atime && opened.uid() == crate::process::effective_uid() {
        restore_access_time(&file, &opened);
    }
    read.map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    if bytes.len() as u64 > limit {
        return Err(format!(
            "{} exceeds the gate's {limit}-byte limit",
            path.display()
        ));
    }
    Ok(bytes)
}

fn restore_access_time(file: &fs::File, before: &fs::Metadata) {
    let (Ok(after), Ok(atime), Ok(mtime)) = (file.metadata(), before.accessed(), before.modified())
    else {
        return;
    };
    if after.modified().is_ok_and(|time| time == mtime)
        && after.accessed().is_ok_and(|time| time > atime)
    {
        // Any unrestored read remains visible to the pruner.
        let _ = file.set_times(fs::FileTimes::new().set_accessed(atime));
    }
}

fn is_safe_relative_subpath(rel: &str) -> bool {
    let path = Path::new(rel);
    !rel.is_empty()
        && !path.is_absolute()
        && path
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
}

enum MappedAbs {
    OriginCheckout(String),
    CurrentCheckout(String),
    OutsideOrSlot,
}

fn map_absolute_path(
    path: &Path,
    origin_top: &Path,
    current_top: &Path,
    canonical_build_dir: &Path,
) -> Result<MappedAbs, String> {
    let normalized = lexically_normalize_abs(path);
    if let Ok(rel) = normalized.strip_prefix(origin_top) {
        let rel = rel
            .to_str()
            .ok_or_else(|| format!("{} is not UTF-8", normalized.display()))?;
        return Ok(MappedAbs::OriginCheckout(rel.to_owned()));
    }
    if let Ok(rel) = normalized.strip_prefix(current_top) {
        let rel = rel
            .to_str()
            .ok_or_else(|| format!("{} is not UTF-8", normalized.display()))?;
        return Ok(MappedAbs::CurrentCheckout(rel.to_owned()));
    }
    if normalized.starts_with(canonical_build_dir) {
        return Ok(MappedAbs::OutsideOrSlot);
    }
    Ok(MappedAbs::OutsideOrSlot)
}

/// Join a package-relative path to `pkg_rel_dir` and lexically normalize `.`
/// and `..`. Returns `None` if the result escapes above the repository top
/// level.
fn join_package_relative(pkg_rel_dir: &str, rel: &str) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    for base in [pkg_rel_dir, rel] {
        for component in Path::new(base).components() {
            match component {
                Component::CurDir => {}
                Component::ParentDir => {
                    parts.pop()?;
                }
                Component::Normal(segment) => {
                    parts.push(segment.to_str()?.to_owned());
                }
                Component::RootDir | Component::Prefix(_) => return None,
            }
        }
    }
    Some(parts.join("/"))
}

/// Lexically normalize an absolute path without touching the filesystem
/// (the origin checkout may no longer exist on disk).
fn lexically_normalize_abs(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_dep_info_for_test(files: &[(u8, &str)], envs: &[(&str, Option<&str>)]) -> Vec<u8> {
        let len_u32 = |len: usize| u32::try_from(len).expect("test length fits in u32");
        let mut out = DEP_INFO_HEADER.to_vec();
        out.extend_from_slice(&len_u32(files.len()).to_le_bytes());
        for (ty, path) in files {
            out.push(*ty);
            out.extend_from_slice(&len_u32(path.len()).to_le_bytes());
            out.extend_from_slice(path.as_bytes());
            out.push(0); // mtime, no checksum
        }
        out.extend_from_slice(&len_u32(envs.len()).to_le_bytes());
        for (key, val) in envs {
            out.extend_from_slice(&len_u32(key.len()).to_le_bytes());
            out.extend_from_slice(key.as_bytes());
            match val {
                None => out.push(0),
                Some(val) => {
                    out.push(1);
                    out.extend_from_slice(&len_u32(val.len()).to_le_bytes());
                    out.extend_from_slice(val.as_bytes());
                }
            }
        }
        out
    }

    #[test]
    fn dep_info_decoder_handles_valid_and_rejects_malformed() {
        let bytes = encode_dep_info_for_test(
            &[
                (PATH_TYPE_PACKAGE_ROOT_RELATIVE, "src/lib.rs"),
                (PATH_TYPE_BUILD_ROOT_RELATIVE, "/repo/shared.txt"),
            ],
            &[("FOO", None), ("BAR", Some("baz"))],
        );
        assert_eq!(
            decode_dep_info(&bytes).expect("valid"),
            vec![
                DepInfoPath::PackageRootRelative("src/lib.rs".to_owned()),
                DepInfoPath::BuildRootRelative("/repo/shared.txt".to_owned()),
            ]
        );

        // Trailing byte refuses.
        let mut trailing = bytes.clone();
        trailing.push(0);
        assert!(decode_dep_info(&trailing).is_err());

        // Truncated refuses.
        assert!(decode_dep_info(&bytes[..bytes.len() - 1]).is_err());

        // Bad header refuses.
        let mut bad_header = bytes.clone();
        bad_header[5] = 2;
        assert!(decode_dep_info(&bad_header).is_err());

        // Checksum tag != 0 refuses.
        let mut checksum = encode_dep_info_for_test(&[(0, "src/lib.rs")], &[]);
        let tag_index = DEP_INFO_HEADER.len() + 4 + 1 + 4 + "src/lib.rs".len();
        checksum[tag_index] = 1;
        assert!(decode_dep_info(&checksum).is_err());

        // Unknown path type refuses.
        let unknown_ty = encode_dep_info_for_test(&[(2, "src/lib.rs")], &[]);
        assert!(decode_dep_info(&unknown_ty).is_err());
    }

    #[test]
    fn path_mapping_normalizes_relative_and_origin_absolute_paths() {
        assert_eq!(
            join_package_relative("crates/a", "src/lib.rs").as_deref(),
            Some("crates/a/src/lib.rs")
        );
        assert_eq!(
            join_package_relative("crates/a", "../../data.txt").as_deref(),
            Some("data.txt")
        );
        assert_eq!(
            join_package_relative("", "./src/main.rs").as_deref(),
            Some("src/main.rs")
        );
        assert_eq!(join_package_relative("crates/a", "../../../outside"), None);

        let origin_top =
            derive_origin_top(Path::new("/a/rust"), Path::new("/b/rust"), Path::new("/b"))
                .expect("origin top");
        assert_eq!(origin_top, PathBuf::from("/a"));
        assert!(
            derive_origin_top(Path::new("/a/other"), Path::new("/b/rust"), Path::new("/b"))
                .is_err()
        );

        let mapped = map_absolute_path(
            Path::new("/a/crates/m/src/../../../shared.txt"),
            Path::new("/a"),
            Path::new("/b"),
            Path::new("/slot/build"),
        )
        .expect("maps");
        assert!(matches!(mapped, MappedAbs::OriginCheckout(ref p) if p == "shared.txt"));
    }

    #[test]
    fn v1_unit_dir_name_splits_on_last_hyphen_with_16_hex() {
        assert_eq!(
            parse_v1_unit_dir_name("my-hyphen-pkg-392ff78fa6d4ed67"),
            Some("my-hyphen-pkg")
        );
        assert_eq!(parse_v1_unit_dir_name("app-0123456789abcdef"), Some("app"));
        assert_eq!(parse_v1_unit_dir_name("app-short"), None);
        assert_eq!(parse_v1_unit_dir_name("-0123456789abcdef"), None);
    }

    const LOCKFILE: &str = r#"
version = 4

[[package]]
name = "app"
version = "0.1.0"
dependencies = ["gitdep", "inactive", "tokio-stream"]

[[package]]
name = "gitdep"
version = "0.1.0"
source = "git+https://example.invalid/gitdep#0123456789abcdef0123456789abcdef01234567"

[[package]]
name = "inactive"
version = "0.1.0"

[[package]]
name = "tokio-stream"
version = "0.1.17"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "0000000000000000000000000000000000000000000000000000000000000000"
"#;

    fn slot_with_units(
        label: &str,
        packages: &[&str],
    ) -> (crate::cargo_layout::support::Fixture, PathBuf) {
        let dir = crate::cargo_layout::support::Fixture::new(label);
        let build = dir.0.join("slot");
        for package in packages {
            fs::create_dir_all(build.join(format!(
                "debug/build/{package}/0123456789abcdef/fingerprint"
            )))
            .expect("unit fingerprint directory");
        }
        (dir, build)
    }

    fn packages_with(local: &[(&str, &str)], lockfile: &Path) -> Result<PackageMap, String> {
        Ok(PackageMap {
            local_in_checkout: local
                .iter()
                .map(|(name, dir)| ((*name).to_owned(), (*dir).to_owned()))
                .collect(),
            known_external: lockfile_external_packages(lockfile)?,
            local_dirs: BTreeSet::new(),
            foreign_dirs: BTreeSet::new(),
        })
    }

    fn collect(build: &Path, packages: &PackageMap) -> Result<BTreeSet<String>, String> {
        collect_slot_inputs(
            build,
            Path::new("/a"),
            Path::new("/b"),
            Path::new("/b"),
            packages,
            &[],
        )
    }

    #[test]
    fn the_lockfile_names_registry_and_git_packages_but_not_path_packages() {
        let dir = crate::cargo_layout::support::Fixture::new("lockfile-external");
        let lockfile = dir.0.join("Cargo.lock");
        fs::write(&lockfile, LOCKFILE).expect("lock file");
        assert_eq!(
            lockfile_external_packages(&lockfile).expect("parses"),
            BTreeSet::from(["gitdep".to_owned(), "tokio-stream".to_owned()])
        );

        // An unreadable or unparseable lock refuses rather than naming nothing.
        assert!(lockfile_external_packages(&dir.0.join("missing.lock"))
            .expect_err("missing")
            .contains("cannot read"));
        fs::write(&lockfile, "[[package]\nname =").expect("corrupt lock");
        assert!(lockfile_external_packages(&lockfile)
            .expect_err("corrupt")
            .contains("cannot parse"));
        fs::write(&lockfile, "[[package]]\nversion = \"1.0.0\"\n").expect("nameless lock");
        assert!(lockfile_external_packages(&lockfile).is_err());

        // A lock past the bound refuses without being parsed; a sparse file
        // keeps the fixture small.
        let oversize = fs::File::create(&lockfile).expect("oversize lock");
        oversize
            .set_len(MAX_LOCKFILE_BYTES + 1)
            .expect("sparse length");
        assert!(lockfile_external_packages(&lockfile)
            .expect_err("oversize")
            .contains("is larger than"));
    }

    #[test]
    fn a_unit_of_a_package_the_lockfile_sources_is_external_even_when_inactive() {
        let dir = crate::cargo_layout::support::Fixture::new("lockfile-units");
        let lockfile = dir.0.join("Cargo.lock");
        fs::write(&lockfile, LOCKFILE).expect("lock file");
        let (_slot_dir, build) =
            slot_with_units("lockfile-units-slot", &["tokio-stream", "gitdep"]);

        // Metadata for this command's features lists neither package.
        let packages = packages_with(&[], &lockfile).expect("lock map");
        assert_eq!(collect(&build, &packages), Ok(BTreeSet::new()));

        // Without the lock's sources the same slot is outside the metadata.
        let metadata_only = PackageMap {
            known_external: BTreeSet::new(),
            ..packages
        };
        let refused = collect(&build, &metadata_only).expect_err("unmapped");
        assert!(
            refused.contains("is outside this checkout's Cargo metadata"),
            "{refused}"
        );
    }

    #[test]
    fn an_unsourced_or_unlisted_package_still_refuses_and_a_clashing_name_is_ambiguous() {
        let dir = crate::cargo_layout::support::Fixture::new("lockfile-refusals");
        let lockfile = dir.0.join("Cargo.lock");
        fs::write(&lockfile, LOCKFILE).expect("lock file");

        // A path package carries no source in the lock, so it is not external.
        let (_a, build) = slot_with_units("lockfile-path-slot", &["inactive"]);
        let packages = packages_with(&[], &lockfile).expect("lock map");
        let refused = collect(&build, &packages).expect_err("path package");
        assert!(refused.contains("`inactive`"), "{refused}");

        // A package the lock does not list at all refuses too.
        let (_b, build) = slot_with_units("lockfile-ghost-slot", &["ghost"]);
        assert!(collect(&build, &packages)
            .expect_err("ghost")
            .contains("`ghost`"));

        // A local package that shares its name with a sourced one is ambiguous.
        let (_c, build) = slot_with_units("lockfile-clash-slot", &["tokio-stream"]);
        let clash = packages_with(&[("tokio-stream", "crates/stream")], &lockfile).expect("map");
        let refused = collect(&build, &clash).expect_err("clash");
        assert!(refused.contains("both local and external"), "{refused}");
    }

    #[test]
    fn empty_v2_unit_stub_is_skipped_while_artifacts_without_fingerprint_refuse() {
        let dir = crate::cargo_layout::support::Fixture::new("v2-stub");
        let build = dir.0.join("debug/build");
        let fp = build.join("app/0123456789abcdef/fingerprint");
        fs::create_dir_all(&fp).expect("fp");
        let stub = build.join("app/fedcba9876543210/out");
        fs::create_dir_all(&stub).expect("empty out stub");

        let mut units = Vec::new();
        collect_v2_units(&build, &mut units).expect("empty stub skipped");
        assert_eq!(units.len(), 1);

        // Once the stub holds a file without a fingerprint dir, it must refuse.
        fs::write(stub.join("artifact.o"), b"obj").expect("artifact");
        let mut units = Vec::new();
        assert!(collect_v2_units(&build, &mut units).is_err());
    }
}
