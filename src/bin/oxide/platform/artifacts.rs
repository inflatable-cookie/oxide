//! The files a platform build returns. Cargo publishes fresh final outputs in
//! Barge's synced tree; its intermediates stay in the machine's own slot.

mod target;

use super::{command, paths, source, workspace};
use crate::cli::{self, Invocation, Profile};
use crate::identity::{self, RunPick};
use crate::{budget, runner, CARGO, MIB};
use barge::run::{LogRef, OutputSpec, OutputStatus, RunRequest, RunResult};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub(crate) const BUILD_PREPARE: &str = "__oxide-barge-build-prepare";
pub(crate) const BUILD_COMMAND: &str = "__oxide-barge-build";
pub(super) const NOT_READY: u8 = 86;
const STAGE: &str = ".oxide-build-outputs";
const STAGED_TARGET: &str = ".oxide-build-outputs/target";
const MODES: &str = ".oxide-build-outputs/executable";
const PER_FILE: u64 = 256 * MIB;
const TOTAL: u64 = 768 * MIB;
const MAX_FILES: usize = 32;

pub(super) struct Plan {
    checkout: PathBuf,
    workspace: String,
    paths: Vec<String>,
    /// When Cargo would otherwise build all binaries, select the same one
    /// as `oxide run`. A placement back here keeps the original Cargo args.
    default_bin: Option<String>,
    inferred_target: Option<target::Inferred>,
}

#[derive(Deserialize, Serialize)]
struct Build {
    workspace: String,
    paths: Vec<String>,
    args: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    inferred_target: Option<target::Inferred>,
}

impl Plan {
    pub(super) fn select(
        invocation: &Invocation,
        root: &Path,
        cwd: &Path,
        env: &[(OsString, OsString)],
        uploaded: &source::Tree<'_>,
    ) -> Result<Self, String> {
        let manifest = command::manifest(invocation, None);
        let selected = match &manifest {
            Some(path) => paths::rebase(
                root,
                cwd,
                "--manifest-path",
                path.to_str().ok_or("--manifest-path must be UTF-8")?,
            )?,
            None => command::nearest_manifest(
                uploaded,
                cwd.strip_prefix(root)
                    .map_err(|_| "build working directory is outside the checkout")?,
            )?
            .ok_or("cannot find Cargo.toml in the uploaded checkout")?
            .into_os_string()
            .into_string()
            .map_err(|_| "the selected manifest path must be UTF-8")?,
        };
        let workspace = workspace::root_of(uploaded, &selected)?;
        // Avoid `root.join("")`, which appends a trailing slash and changes
        // the checkout digest used to look up owned-output receipts and locks.
        let checkout = if workspace.is_empty() {
            root.to_path_buf()
        } else {
            root.join(&workspace)
        };
        let checkout = fs::canonicalize(&checkout).unwrap_or(checkout);
        let inferred_target = if invocation.artifacts.is_empty() && invocation.targets.is_empty() {
            let nested = cwd
                .strip_prefix(root)
                .map_err(|_| "build working directory is outside the checkout")?;
            Some(target::for_plan(
                &invocation.cargo_args,
                nested,
                env,
                uploaded,
            )?)
        } else {
            None
        };
        let (paths, default_bin) = if invocation.artifacts.is_empty() {
            let target = inferred_target.as_ref().and_then(target::Inferred::triple);
            derive(invocation, cwd, manifest.as_deref(), target)?
        } else {
            (invocation.artifacts.clone(), None)
        };
        validate_paths(&paths)?;
        for path in &paths {
            if !path.starts_with("target/") {
                require_ignored(&checkout, path)?;
            }
        }
        Ok(Self {
            checkout,
            workspace,
            paths,
            default_bin,
            inferred_target,
        })
    }

    pub(super) fn launch(
        &self,
        mut command: command::RemoteCommand,
        request: &mut RunRequest,
    ) -> Result<(), String> {
        if let Some(binary) = &self.default_bin {
            command
                .argv
                .splice(2..2, ["--bin".to_owned(), binary.clone()]);
        }
        let build = serde_json::to_string(&Build {
            workspace: self.workspace.clone(),
            paths: self.paths.clone(),
            args: command.argv.split_off(2),
            inferred_target: self.inferred_target.clone(),
        })
        .map_err(|error| format!("cannot send build outputs: {error}"))?;

        request.command = vec!["oxide".to_owned(), BUILD_COMMAND.to_owned(), build.clone()];
        request.prepare = Some(
            ["oxide".to_owned(), BUILD_PREPARE.to_owned(), build]
                .into_iter()
                .chain(command.prepare)
                .collect(),
        );
        request.env = command.env;
        request.outputs = self
            .paths
            .iter()
            .map(|path| OutputSpec {
                path: collected_path(&self.workspace, path),
                max_bytes: PER_FILE,
            })
            .chain([OutputSpec {
                path: MODES.to_owned(),
                max_bytes: MAX_FILES as u64,
            }])
            .collect();
        request.outputs_max_bytes = Some(TOTAL);
        Ok(())
    }

    pub(super) fn artifact_paths(&self) -> std::collections::BTreeMap<String, &str> {
        self.paths
            .iter()
            .map(|path| (collected_path(&self.workspace, path), path.as_str()))
            .collect()
    }

    pub(super) fn check_record(&self, record: &Path) -> Result<(), String> {
        let record = paths::resolve(record);
        for path in &self.paths {
            let artifact = paths::resolve(&self.checkout.join(path));
            if artifact
                .as_os_str()
                .eq_ignore_ascii_case(record.as_os_str())
            {
                return Err(format!(
                    "--run-result names artifact {path:?}; use a separate file"
                ));
            }
        }
        Ok(())
    }

    pub(super) fn retrieve(
        &self,
        result: &RunResult,
        run_result: Option<&Path>,
        fetch: impl Fn(&LogRef, &str, &Path) -> Result<barge_machine::FetchedOutput, String>,
        publish: impl FnOnce(
            &Path,
            &[crate::outputs::ReturnedArtifact<'_>],
            Option<&Path>,
        ) -> Result<(), String>,
    ) -> Result<(), String> {
        let files: Vec<_> = self
            .paths
            .iter()
            .map(|path| (path.as_str(), collected_path(&self.workspace, path)))
            .chain([("artifact executable modes", MODES.to_owned())])
            .collect();
        // Check every status before fetching. The Barge run can exit 0 even
        // when none of its declared files were retained.
        let mut remaining = TOTAL;
        let records = files
            .iter()
            .map(|(name, remote)| {
                let record = result
                    .outputs
                    .iter()
                    .find(|entry| entry.path == *remote)
                    .ok_or_else(|| format!("artifact {name:?}: missing collection record"))?;
                if record.status != OutputStatus::Collected {
                    let status = serde_json::to_value(record.status)
                        .ok()
                        .and_then(|value| value.as_str().map(str::to_owned))
                        .unwrap_or_else(|| "unknown".to_owned());
                    return Err(format!("artifact {name:?}: {status}"));
                }
                let size = record
                    .bytes
                    .ok_or_else(|| format!("artifact {name:?}: missing collected size"))?;
                let limit = if remote == MODES {
                    MAX_FILES as u64
                } else {
                    PER_FILE
                };
                if size > limit.min(remaining) {
                    return Err(format!("artifact {name:?}: too_large"));
                }
                remaining -= size;
                Ok(record)
            })
            .collect::<Result<Vec<_>, String>>()?;
        let temp = tempfile::Builder::new()
            .prefix("oxide-artifacts-")
            .tempdir()
            .map_err(|error| format!("cannot stage build artifacts: {error}"))?;
        let mut fetched = Vec::with_capacity(files.len());
        for (index, ((name, remote), record)) in files.into_iter().zip(records).enumerate() {
            let path = temp.path().join(index.to_string());
            let received = fetch(&result.log, &remote, &path)
                .map_err(|error| format!("artifact {name:?}: fetch failed: {error}"))?;
            // Bind Barge's verified transfer to this run's original record.
            if record.bytes != Some(received.bytes)
                || record.sha256.as_deref() != Some(&received.sha256)
            {
                return Err(format!(
                    "artifact {name:?}: fetch failed: size or digest differs from the run result"
                ));
            }
            fetched.push(path);
        }
        let modes_path = fetched.pop().ok_or("missing artifact executable modes")?;
        let modes = fs::read(modes_path)
            .map_err(|error| format!("cannot read artifact executable modes: {error}"))?;
        if modes.len() != self.paths.len() || modes.iter().any(|mode| !matches!(mode, b'0' | b'1'))
        {
            return Err("artifact executable modes: invalid fetched record".to_owned());
        }
        let artifacts: Vec<_> = self
            .paths
            .iter()
            .zip(&fetched)
            .zip(modes)
            .map(|((path, staged), mode)| crate::outputs::ReturnedArtifact {
                path,
                staged,
                executable: mode == b'1',
            })
            .collect();
        for artifact in &artifacts {
            if !artifact.path.starts_with("target/") {
                require_ignored(&self.checkout, artifact.path)?;
            }
        }
        publish(&self.checkout, &artifacts, run_result)
    }
}

fn derive(
    invocation: &Invocation,
    cwd: &Path,
    manifest: Option<&Path>,
    build_target: Option<&str>,
) -> Result<(Vec<String>, Option<String>), String> {
    let args = &invocation.cargo_args;
    let bins = cli::flag_values(args, "--bin");
    let examples = cli::flag_values(args, "--example");
    let has = |flags: &[&str]| {
        args.iter()
            .take_while(|arg| *arg != "--")
            .filter_map(|arg| arg.to_str())
            .any(|arg| flags.contains(&arg.split('=').next().unwrap_or_default()))
    };
    let explicit = "name the files with --artifact";
    if has(&[
        "--bins",
        "--examples",
        "--all-targets",
        "--tests",
        "--benches",
        "--test",
        "--bench",
    ]) {
        return Err(format!(
            "cannot infer artifacts for this target selection; {explicit}"
        ));
    }
    let default_bin = if bins.is_empty() && examples.is_empty() {
        let packages = args
            .iter()
            .take_while(|arg| *arg != "--")
            .filter_map(|arg| arg.to_str())
            .filter(|arg| {
                *arg == "--package" || arg.starts_with("--package=") || arg.starts_with("-p")
            })
            .take(2)
            .count();
        if packages > 1 || has(&["--lib", "--workspace", "--all", "--exclude"]) {
            return Err(format!("cannot infer a binary for this build; {explicit}"));
        }
        match identity::run_pick(CARGO, Some(cwd), manifest, invocation.package.as_deref())? {
            RunPick::Bin(bin) => Some(bin),
            RunPick::Ambiguous(names) => {
                return Err(format!(
                    "cannot determine a binary to return; use --bin or set default-run. Available binaries: {}",
                    names.join(", ")
                ));
            }
            RunPick::Unresolved => {
                return Err(format!("cannot infer a binary to return; {explicit}"))
            }
        }
    } else {
        None
    };
    let targets: Vec<&str> = if invocation.targets.is_empty() {
        vec![build_target.unwrap_or_default()]
    } else {
        invocation.targets.iter().map(String::as_str).collect()
    };
    let profile = if invocation.profile == Profile::Release {
        "release"
    } else {
        "debug"
    };
    let mut paths = BTreeSet::new();
    for target in targets {
        let directory = if target.is_empty() {
            format!("target/{profile}")
        } else if crate::layout::plain_triple(target) && target != "host-tuple" {
            format!("target/{target}/{profile}")
        } else {
            return Err(format!(
                "cannot infer outputs for target {target:?}; {explicit}"
            ));
        };
        let extension = if target.split('-').any(|part| part == "windows") {
            ".exe"
        } else if target.starts_with("wasm32-") || target.starts_with("wasm64-") {
            ".wasm"
        } else {
            ""
        };
        for (folder, names) in [("", &bins), ("examples/", &examples)] {
            for name in names
                .iter()
                .chain(default_bin.iter().filter(|_| folder.is_empty()))
            {
                if name.contains('/') || name.is_empty() || matches!(name.as_str(), "." | "..") {
                    return Err(format!("cannot infer an artifact for {name:?}; {explicit}"));
                }
                paths.insert(format!("{directory}/{folder}{name}{extension}"));
            }
        }
    }
    Ok((paths.into_iter().collect(), default_bin))
}

fn validate_paths(paths: &[String]) -> Result<(), String> {
    if paths.is_empty() || paths.len() > MAX_FILES {
        return Err(format!(
            "a platform build returns between 1 and {MAX_FILES} files"
        ));
    }
    let mut seen = BTreeSet::new();
    for path in paths {
        barge::run::validate_output_path(path).map_err(|error| error.to_string())?;
        if path.contains(['*', '?', '[', ']'])
            || path.chars().any(char::is_control)
            || path.split('/').any(|part| {
                [".git", ".oxide-outputs", ".oxide-output.json", STAGE]
                    .iter()
                    .any(|reserved| part.eq_ignore_ascii_case(reserved))
            })
        {
            return Err(format!(
                "artifact {path:?}: expected a final file inside the workspace"
            ));
        }
        if path == "target"
            || path.strip_prefix("target/").is_some_and(|rest| {
                rest.split('/').any(|part| {
                    matches!(
                        part,
                        "deps"
                            | ".fingerprint"
                            | "incremental"
                            | "build"
                            | ".cargo-lock"
                            | ".rustc_info.json"
                            | "CACHEDIR.TAG"
                    )
                })
            })
        {
            return Err(format!(
                "artifact {path:?}: expected a final file in target/"
            ));
        }
        if !seen.insert(path.as_str()) {
            return Err(format!("artifact {path:?} was declared twice"));
        }
    }
    for path in paths {
        if path
            .match_indices('/')
            .any(|(index, _)| seen.contains(&path[..index]))
        {
            return Err(format!("artifact {path:?} overlaps another file"));
        }
    }
    Ok(())
}

fn require_ignored(workspace: &Path, path: &str) -> Result<(), String> {
    let mut git = Command::new("git");
    crate::guidance::remove_git_environment(&mut git);
    git.current_dir(workspace)
        .args(["check-ignore", "--quiet", "--", path]);
    if budget::output(&mut git).is_ok_and(|output| output.status.success()) {
        Ok(())
    } else {
        Err(format!("artifact {path:?}: add this generated file to Git's ignore rules, or put it under target/"))
    }
}

fn collected_path(workspace: &str, file: &str) -> String {
    if file.starts_with("target/") {
        format!("{STAGE}/{file}")
    } else if workspace.is_empty() {
        file.to_owned()
    } else {
        format!("{workspace}/{file}")
    }
}

fn parse_build(args: &[OsString]) -> Result<(PathBuf, PathBuf, Build, Invocation), String> {
    let cache = runner::barge_slot()?.ok_or("remote build requires a Barge slot")?;
    let work =
        PathBuf::from(std::env::var_os("BARGE_WORK_DIR").ok_or("BARGE_WORK_DIR is missing")?);
    let data = args
        .first()
        .and_then(|data| data.to_str())
        .ok_or("missing remote build declaration")?;
    let build: Build = serde_json::from_str(data)
        .map_err(|error| format!("invalid remote build declaration: {error}"))?;
    validate_paths(&build.paths)?;
    if !build.workspace.is_empty() {
        barge::run::validate_output_path(&build.workspace).map_err(|error| error.to_string())?;
    }
    let invocation = cli::parse_leased(
        "build",
        &build.args.iter().map(OsString::from).collect::<Vec<_>>(),
    )?;
    Ok((cache, work, build, invocation))
}

/// Run #472's probe in the very directory and environment Cargo will use.
/// The private exit distinguishes a readiness refusal from Barge and fetch failures.
pub(crate) fn prepare_build(args: &[OsString]) -> Result<u8, String> {
    let (cache, _, build, invocation) = parse_build(args)?;
    let target = build
        .inferred_target
        .as_ref()
        .map_or(Ok(()), target::Inferred::check_machine);
    if let Err(reason) = target.and_then(|()| crate::cross::check(&invocation)) {
        eprintln!("oxide: {reason}");
        return Ok(NOT_READY);
    }
    let (_, fetch) = args
        .split_first()
        .ok_or("missing remote build declaration")?;
    let (cargo, args) = fetch
        .split_first()
        .filter(|(cargo, _)| *cargo == "cargo")
        .ok_or("missing remote Cargo fetch")?;
    let mut command = Command::new(cargo);
    command
        .args(args)
        .env("CARGO_TARGET_DIR", cache.join("target"))
        .env("CARGO_NET_GIT_FETCH_WITH_CLI", "true")
        .stdin(Stdio::null());
    if let Some(home) = runner::barge_cargo_home() {
        command.env("CARGO_HOME", home);
    }
    Err(format!(
        "cannot start remote Cargo fetch: {}",
        command.exec()
    ))
}

pub(crate) fn execute_build(args: &[OsString]) -> Result<u8, String> {
    let (cache, work, build, invocation) = parse_build(args)?;
    let stage = work.join(STAGE);
    fs::create_dir(&stage)
        .map_err(|error| format!("cannot create fresh build output staging directory: {error}"))?;
    // An explicit work-tree output must be generated by this run. Refuse an
    // uploaded source file or a leftover from any earlier run.
    for path in build
        .paths
        .iter()
        .filter(|path| !path.starts_with("target/"))
    {
        let source = work.join(collected_path(&build.workspace, path));
        match fs::symlink_metadata(&source) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            _ => {
                return Err(format!(
                    "artifact {path:?}: expected an absent generated file before building"
                ))
            }
        }
    }
    let code = runner::run_barge_slot(invocation, &cache, Some(&work.join(STAGED_TARGET)))?;
    if code == 0 {
        let modes: Vec<_> = build
            .paths
            .iter()
            .map(|path| {
                let executable =
                    fs::symlink_metadata(work.join(collected_path(&build.workspace, path)))
                        .is_ok_and(|metadata| {
                            metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
                        });
                if executable {
                    b'1'
                } else {
                    b'0'
                }
            })
            .collect();
        fs::write(work.join(MODES), modes)
            .map_err(|error| format!("cannot stage artifact executable modes: {error}"))?;
    }
    Ok(code)
}
