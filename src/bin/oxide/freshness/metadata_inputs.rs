//! A bounded, read-only observation of the inputs to the freshness probe.
//! An unsupported Cargo input or an incomplete observation disables reuse.

use super::{resolve_graph, Resolution};
use crate::{budget, cargo_home, wrapper, MIB};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fs::{self, Metadata};
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

const MAX_PATHS: usize = 16_384;
const MAX_BYTES: u64 = 32 * MIB;
const MAX_MANIFEST_BYTES: u64 = MIB;
const OBSERVE_TIME: Duration = Duration::from_secs(2);

#[derive(Eq, PartialEq)]
pub(super) struct Inputs {
    cwd: PathBuf,
    cargo_version: String,
    args: Vec<OsString>,
    environment: BTreeMap<OsString, OsString>,
    paths: BTreeMap<PathBuf, Option<Stamp>>,
    documents: BTreeMap<PathBuf, [u8; 32]>,
    manifests: BTreeSet<PathBuf>,
}

#[derive(Eq, PartialEq)]
struct Stamp {
    dev: u64,
    ino: u64,
    mode: u32,
    size: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl From<&Metadata> for Stamp {
    fn from(meta: &Metadata) -> Self {
        Self {
            dev: meta.dev(),
            ino: meta.ino(),
            mode: meta.mode(),
            size: meta.size(),
            modified: (meta.mtime(), meta.mtime_nsec()),
            changed: (meta.ctime(), meta.ctime_nsec()),
        }
    }
}

impl Inputs {
    pub(super) fn observe(checkout: &Path, request: &Resolution, version: &str) -> Option<Self> {
        // Custom config layers and unstable resolution can read other files.
        // They still take the ordinary probe path.
        if request
            .args
            .iter()
            .any(|arg| !matches!(arg.to_str(), Some("--offline" | "--locked" | "--frozen")))
            || !wrapper::Policy::from_env().bypasses()
        {
            return None;
        }
        let environment: BTreeMap<_, _> = std::env::vars_os().collect();
        if environment.keys().any(|name| {
            let name = name.to_string_lossy();
            matches!(
                name.as_ref(),
                "RUSTC"
                    | "RUSTC_BOOTSTRAP"
                    | "RUSTC_WORKSPACE_WRAPPER"
                    | "CARGO_BUILD_RUSTC"
                    | "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER"
                    | "CARGO_BUILD_TARGET"
                    | "CARGO_PATHS"
            ) || ["CARGO_PATCH_", "CARGO_SOURCE_", "CARGO_UNSTABLE_"]
                .iter()
                .any(|prefix| name.starts_with(prefix))
        }) {
            return None;
        }
        let cwd = std::env::current_dir().ok()?;
        let mut scan = Scan::new(&cwd, request, version, environment);
        let home = cargo_home::resolve().ok()?;
        scan.config(&cwd, &home)?;
        scan.program("cargo")?;
        scan.program("rustc")?;
        scan.document(&checkout.join("Cargo.lock"), 16 * MIB)?;

        // A standalone manifest may become a member of a parent workspace.
        for dir in checkout.ancestors().skip(1) {
            let manifest = dir.join("Cargo.toml");
            if scan.mark(&manifest).ok()?.is_some() {
                scan.document(&manifest, MAX_MANIFEST_BYTES)?;
            }
        }
        scan.workspace(checkout)?;
        scan.within_limits().then_some(scan.inputs)
    }

    pub(super) fn covers(&self, checkout: &Path, metadata: &Value) -> bool {
        if metadata
            .get("workspace_root")
            .and_then(Value::as_str)
            .map(Path::new)
            != Some(checkout)
        {
            return false;
        }
        resolve_graph(metadata).is_ok_and(|graph| {
            graph
                .local
                .iter()
                .all(|(_, manifest)| self.manifests.contains(manifest))
                && graph
                    .targets
                    .iter()
                    .all(|path| self.paths.get(path).is_some_and(Option::is_some))
        })
    }
}

struct Scan {
    inputs: Inputs,
    deadline: Instant,
    bytes: u64,
}

impl Scan {
    fn new(
        cwd: &Path,
        request: &Resolution,
        version: &str,
        environment: BTreeMap<OsString, OsString>,
    ) -> Self {
        Self {
            inputs: Inputs {
                cwd: cwd.to_path_buf(),
                cargo_version: version.to_owned(),
                args: request.args.clone(),
                environment,
                paths: BTreeMap::new(),
                documents: BTreeMap::new(),
                manifests: BTreeSet::new(),
            },
            deadline: Instant::now() + budget::clamp(OBSERVE_TIME),
            bytes: 0,
        }
    }

    fn config(&mut self, cwd: &Path, home: &Path) -> Option<()> {
        for dir in wrapper::config_directories(cwd, home) {
            // Record absent candidates too, including the higher-priority
            // legacy name beside an existing config.toml. A directory stamp
            // also catches creation and removal within the probe window.
            self.mark(&dir).ok()?;
            let mut effective = None;
            for path in wrapper::config_candidates(&dir) {
                if self.mark(&path).ok()?.is_some() && effective.is_none() {
                    effective = Some(path);
                }
            }
            if let Some(path) = effective {
                let config = self.toml(&path)?;
                if ["include", "paths", "patch", "source", "unstable", "env"]
                    .iter()
                    .any(|key| config.get(key).is_some())
                    || ["rustc", "rustc-workspace-wrapper", "target"]
                        .iter()
                        .any(|key| {
                            config
                                .get("build")
                                .and_then(|build| build.get(key))
                                .is_some()
                        })
                {
                    return None;
                }
            }
            self.mark(&dir).ok()?;
        }
        Some(())
    }

    fn within_limits(&self) -> bool {
        self.inputs.paths.len() < MAX_PATHS
            && Instant::now() < self.deadline
            && crate::process::received_signal().is_none()
    }

    // Return the absence of a path separately from an incomplete observation.
    fn mark(&mut self, path: &Path) -> Result<Option<Metadata>, ()> {
        if !self.within_limits() {
            return Err(());
        }
        let meta = match fs::metadata(path) {
            Ok(meta) => Some(meta),
            Err(error) if error.kind() == ErrorKind::NotFound => None,
            Err(_) => return Err(()),
        };
        let stamp = meta.as_ref().map(Stamp::from);
        if let Some(previous) = self.inputs.paths.insert(path.to_owned(), stamp) {
            if self.inputs.paths.get(path) != Some(&previous) {
                return Err(());
            }
        }
        Ok(meta)
    }

    fn document(&mut self, path: &Path, limit: u64) -> Option<Vec<u8>> {
        self.mark(path).ok()??;
        let bytes = cargo_home::read_regular(path, limit, true).ok()??;
        self.mark(path).ok()??;
        self.bytes += bytes.len() as u64;
        if self.bytes > MAX_BYTES {
            return None;
        }
        self.inputs
            .documents
            .insert(path.to_owned(), Sha256::digest(&bytes).into());
        Some(bytes)
    }

    fn toml(&mut self, path: &Path) -> Option<Value> {
        let bytes = self.document(path, MAX_MANIFEST_BYTES)?;
        toml::from_str(std::str::from_utf8(&bytes).ok()?).ok()
    }

    fn program(&mut self, name: &str) -> Option<()> {
        let path = self.inputs.environment.get(OsStr::new("PATH"))?.clone();
        let mut found = false;
        for dir in std::env::split_paths(&path) {
            let path = self.inputs.cwd.join(dir).join(name);
            let Some(meta) = self.mark(&path).ok()? else {
                continue;
            };
            if !meta.is_file() || meta.mode() & 0o111 == 0 {
                continue;
            }
            // Check every candidate. Executable mode bits alone do not say
            // which entry exec will be able to use.
            found = true;
            // Rustup's proxies are symlinks or hardlinks to the adjacent
            // rustup. Ask rustup to resolve the actual executable, including
            // settings, directory overrides and rust-toolchain files.
            let rustup = path.with_file_name("rustup");
            if self
                .mark(&rustup)
                .ok()?
                .is_some_and(|tool| tool.dev() == meta.dev() && tool.ino() == meta.ino())
            {
                let mut command = Command::new(rustup);
                command
                    .args(["which", name])
                    .env("RUSTUP_AUTO_INSTALL", "0");
                let timeout = self.deadline.saturating_duration_since(Instant::now());
                let output = cargo_home::bounded_stdout(command, timeout, 4096).ok()?;
                let selected = Path::new(std::str::from_utf8(&output).ok()?.trim());
                if !selected.is_absolute() || !self.mark(selected).ok()??.is_file() {
                    return None;
                }
            }
        }
        found.then_some(())
    }

    fn workspace(&mut self, checkout: &Path) -> Option<()> {
        let mut pending = vec![checkout.join("Cargo.toml")];
        while let Some(path) = pending.pop() {
            let canonical = fs::canonicalize(&path).ok()?;
            if !canonical.starts_with(checkout) || canonical != path {
                // An aliased manifest or a path outside this workspace can
                // discover packages and targets through another directory.
                return None;
            }
            if !self.inputs.manifests.insert(path.clone()) {
                continue;
            }
            let manifest = self.toml(&path)?;
            if manifest.get("cargo-features").is_some() {
                return None;
            }
            let dir = path.parent()?;
            for parent in dir
                .ancestors()
                .skip(1)
                .take_while(|parent| parent.starts_with(checkout))
            {
                let ancestor = parent.join("Cargo.toml");
                if self.mark(&ancestor).ok()?.is_some() {
                    pending.push(ancestor);
                }
            }
            for dependency in manifest_paths(&manifest)? {
                let declared = dir.join(dependency).join("Cargo.toml");
                self.mark(&declared).ok()??;
                let dep = fs::canonicalize(declared).ok()?;
                pending.push(dep);
            }
            if let Some(package) = manifest.get("package") {
                self.targets(dir, &manifest, package)?;
            }
        }
        Some(())
    }

    fn targets(&mut self, dir: &Path, manifest: &Value, package: &Value) -> Option<()> {
        // Cargo infers targets by name and presence, including ignored files.
        // Keep directory stamps as well as the candidate paths to notice
        // additions/removals during the original probe.
        for subdir in ["", "src", "src/bin", "tests", "examples", "benches"] {
            let directory = dir.join(subdir);
            if self.mark(&directory).ok()?.is_none() {
                continue;
            }
            for entry in fs::read_dir(&directory).ok()? {
                let path = entry.ok()?.path();
                let meta = self.mark(&path).ok()?;
                if !matches!(subdir, "" | "src") && meta.is_some_and(|meta| meta.is_dir()) {
                    self.mark(&path.join("main.rs")).ok()?;
                }
            }
            self.mark(&directory).ok()??;
        }
        for path in manifest
            .get("lib")
            .into_iter()
            .chain(
                ["bin", "test", "example", "bench"]
                    .into_iter()
                    .filter_map(|key| manifest.get(key)?.as_array())
                    .flatten(),
            )
            .filter_map(|target| target.get("path")?.as_str())
            .chain(package.get("build").and_then(Value::as_str))
        {
            self.mark(&dir.join(path)).ok()?;
        }
        Some(())
    }
}

// Follow explicit workspace members and all path dependencies, including
// inactive ones. Cargo can add members through path dependencies. Globs and
// other workspace discovery that we can't enumerate use a fresh probe.
fn manifest_paths(manifest: &Value) -> Option<Vec<&str>> {
    let workspace = manifest.get("workspace");
    let mut paths = Vec::new();
    for key in ["members", "default-members"] {
        if let Some(members) = workspace.and_then(|workspace| workspace.get(key)) {
            for member in members.as_array()? {
                let member = member.as_str()?;
                if member.contains(['*', '?', '[', ']']) {
                    return None;
                }
                paths.push(member);
            }
        }
    }
    if let Some(workspace) = manifest.pointer("/package/workspace") {
        paths.push(workspace.as_str()?);
    }
    let targets = manifest.get("target").and_then(Value::as_object);
    for table in std::iter::once(manifest)
        .chain(workspace)
        .chain(targets.into_iter().flat_map(serde_json::Map::values))
    {
        for key in [
            "dependencies",
            "build-dependencies",
            "dev-dependencies",
            "build_dependencies",
            "dev_dependencies",
        ] {
            if let Some(dependencies) = table.get(key) {
                paths.extend(path_dependencies(dependencies)?);
            }
        }
    }
    if let Some(patches) = manifest.get("patch") {
        for dependencies in patches.as_object()?.values() {
            paths.extend(path_dependencies(dependencies)?);
        }
    }
    if let Some(replacements) = manifest.get("replace") {
        paths.extend(path_dependencies(replacements)?);
    }
    Some(paths)
}

fn path_dependencies(table: &Value) -> Option<impl Iterator<Item = &str>> {
    Some(
        table
            .as_object()?
            .values()
            .filter_map(|dependency| dependency.get("path")?.as_str()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_fixture::TempDir;
    use std::time::UNIX_EPOCH;

    fn scan(cwd: &Path) -> Scan {
        Scan::new(cwd, &Resolution::default(), "fixture", BTreeMap::new())
    }

    #[test]
    fn config_candidates_include_absent_names_and_notice_transient_creation() {
        let fixture = TempDir::new("metadata-config-candidates").unwrap();
        let ancestor = fixture.path().join(".cargo");
        let home = fixture.path().join("cargo-home");
        let cwd = fixture.path().join("workspace/member");
        fs::create_dir_all(&cwd).unwrap();
        fs::create_dir(&ancestor).unwrap();
        fs::create_dir(&home).unwrap();
        let modern = ancestor.join("config.toml");
        fs::write(&modern, "build.jobs = 1").unwrap();
        fs::File::open(&ancestor)
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_secs(60))
            .unwrap();

        let mut before = scan(&cwd);
        before.config(&cwd, &home).unwrap();
        for path in [
            ancestor.join("config"),
            cwd.join(".cargo/config"),
            cwd.join(".cargo/config.toml"),
            home.join("config"),
            home.join("config.toml"),
        ] {
            assert!(
                matches!(before.inputs.paths.get(&path), Some(None)),
                "{path:?}"
            );
        }

        let legacy = ancestor.join("config");
        fs::write(&legacy, "build.jobs = 2").unwrap();
        let mut created = scan(&cwd);
        created.config(&cwd, &home).unwrap();
        assert!(created.inputs.documents.contains_key(&legacy));
        assert!(!created.inputs.documents.contains_key(&modern));
        assert!(before.inputs != created.inputs);

        fs::remove_file(legacy).unwrap();
        let mut removed = scan(&cwd);
        removed.config(&cwd, &home).unwrap();
        assert_eq!(before.inputs.documents, removed.inputs.documents);
        assert!(before.inputs != removed.inputs);
    }

    #[test]
    fn config_path_patches_disable_reuse() {
        let fixture = TempDir::new("metadata-config-patch").unwrap();
        let home = fixture.path().join("cargo-home");
        fs::create_dir(&home).unwrap();
        fs::write(
            home.join("config.toml"),
            "[patch.crates-io]\ndep = { path = 'dep' }\n",
        )
        .unwrap();
        assert!(scan(fixture.path()).config(fixture.path(), &home).is_none());
    }

    #[test]
    fn glob_workspace_members_disable_reuse() {
        let fixture = TempDir::new("metadata-workspace-glob").unwrap();
        let workspace = fixture.path();
        fs::write(
            workspace.join("Cargo.toml"),
            "[workspace]\nmembers = ['crates/*']\n",
        )
        .unwrap();
        assert!(scan(workspace).workspace(workspace).is_none());
    }

    #[test]
    fn path_dependencies_outside_the_workspace_disable_reuse() {
        let fixture = TempDir::new("metadata-workspace-external").unwrap();
        let workspace = fixture.path().join("workspace");
        let dependency = fixture.path().join("dep");
        fs::create_dir(&workspace).unwrap();
        fs::create_dir(&dependency).unwrap();
        fs::write(
            workspace.join("Cargo.toml"),
            "[package]\nname = 'fixture'\nversion = '0.1.0'\n[dependencies]\ndep = { path = '../dep' }\n",
        )
        .unwrap();
        fs::write(
            dependency.join("Cargo.toml"),
            "[package]\nname = 'dep'\nversion = '0.1.0'\n",
        )
        .unwrap();
        assert!(scan(&workspace).workspace(&workspace).is_none());
    }
}
