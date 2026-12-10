//! Publish verified remote artifacts under the checkout barrier. A committed
//! link is the only authority to write to an owned root.

use super::bind::check_bound_root;
use super::receipt::{
    link_path, member_destination, read_marker, LayoutKind, Receipt, ReceiptState, Selected,
};
use super::root::{recreate_target_directory, spec_for};
use super::transition::{transition_at, NonceAuthority, Start};
use super::{Context, TargetState, MEMBER};
use crate::child_temp::Dir;
use crate::layout::{Declaration, Member};
use crate::store::{CheckoutCustody, Store, WaitAccounting};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fs::{File, Permissions};
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};

pub(crate) struct ReturnedArtifact<'a> {
    pub(crate) path: &'a str,
    pub(crate) staged: &'a Path,
    pub(crate) executable: bool,
}

pub(crate) fn publish_returned(
    workspace: &Path,
    artifacts: &[ReturnedArtifact<'_>],
    run_result: Option<&Path>,
    nested: bool,
    store: Option<Store>,
) -> Result<(), String> {
    let context = Context::new(
        store
            .as_ref()
            .map(|store| store.owner_control().to_path_buf()),
        workspace.to_path_buf(),
    );
    let Some(store) = store else {
        return publish(&context, artifacts, run_result);
    };
    // A parent in this checkout cannot finish while it waits for its child.
    if nested && store.checkout_custody(workspace, 0)? == CheckoutCustody::Writers {
        return Err(
            "cannot publish remote artifacts while the outer session holds this checkout"
                .to_owned(),
        );
    }
    let guard = super::barrier(&store, workspace, &mut WaitAccounting::default())?;
    let outcome = (|| {
        let _binding = store.lock_binding(workspace)?;
        super::refuse_unknown_custody(&store, workspace, "publish remote artifacts")?;
        publish(&context, artifacts, run_result)
    })();
    super::release_barrier(&store, guard, outcome)
}

pub(super) fn publish(
    context: &Context,
    artifacts: &[ReturnedArtifact<'_>],
    run_result: Option<&Path>,
) -> Result<(), String> {
    let mut receipt = context.receipt()?;
    let planned = artifacts
        .iter()
        .map(|artifact| {
            plan_artifact(context, receipt.as_ref(), artifact.path).map_err(|error| {
                format!("artifact {:?}: cannot place output: {error}", artifact.path)
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut to_bind = BTreeMap::new();
    for item in &planned {
        if let ArtifactPlan::BindNew { member, wanted } = item {
            to_bind
                .entry(member.clone())
                .or_insert_with(|| wanted.clone());
        }
    }
    let destinations = if to_bind.is_empty() {
        planned
            .into_iter()
            .zip(artifacts)
            .map(|(item, artifact)| match item {
                ArtifactPlan::Local => Ok(local_destination(context, artifact.path)),
                ArtifactPlan::Bound(destination) => Ok(destination),
                ArtifactPlan::BindNew { .. } => unreachable!("to_bind was empty"),
            })
            .collect::<Result<Vec<_>, String>>()?
    } else {
        let current = receipt
            .as_ref()
            .ok_or("cannot bind an owned output member without a receipt")?;
        let updated = bind_missing_members(context, current, &to_bind).map_err(|error| {
            let path = artifacts
                .iter()
                .zip(&planned)
                .find_map(|(artifact, item)| {
                    matches!(item, ArtifactPlan::BindNew { .. }).then_some(artifact.path)
                })
                .unwrap_or("target");
            format!("artifact {path:?}: cannot place output: {error}")
        })?;
        receipt = Some(updated);
        artifacts
            .iter()
            .map(|artifact| {
                destination(context, receipt.as_ref(), artifact.path).map_err(|error| {
                    format!("artifact {:?}: cannot place output: {error}", artifact.path)
                })
            })
            .collect::<Result<Vec<_>, _>>()?
    };
    let receipt = receipt.as_ref();
    let members: BTreeSet<_> = destinations
        .iter()
        .filter_map(|place| place.member.as_deref())
        .collect();
    let _holds = match (context.control(), receipt) {
        (Some(control), Some(receipt)) if !members.is_empty() => {
            crate::prune::hold_outputs(control, receipt, |member| members.contains(member))?
        }
        _ => Vec::new(),
    };
    let staged = artifacts
        .iter()
        .zip(destinations)
        .enumerate()
        .map(|(index, (artifact, destination))| {
            stage(&destination, artifact, run_result, index).map_err(|error| {
                format!("artifact {:?}: cannot stage output: {error}", artifact.path)
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    for (artifact, staged) in artifacts.iter().zip(staged) {
        if crate::process::received_signal().is_some() {
            return Err("interrupted while publishing remote artifacts".to_owned());
        }
        staged.commit().map_err(|error| {
            format!("artifact {:?}: cannot place output: {error}", artifact.path)
        })?;
    }
    Ok(())
}

fn bind_missing_members(
    context: &Context,
    receipt: &Receipt,
    to_bind: &BTreeMap<String, Selected>,
) -> Result<Receipt, String> {
    match context.target()? {
        TargetState::RealEmpty | TargetState::RealNonEmpty => {}
        TargetState::Missing => recreate_target_directory(&context.workspace)?,
        state => {
            return Err(format!(
                "{} is {}; a checkout that places outputs at profile members requires a real target directory",
                context.link().display(),
                state.label()
            ))
        }
    }
    let mut current = receipt.clone();
    for (member, wanted) in to_bind {
        let spec = spec_for(wanted);
        current = transition_at(
            context,
            &current,
            member,
            &spec,
            Start::Any,
            NonceAuthority::Unkeyed,
        )?;
        let bound = current
            .selected_for(member)
            .ok_or_else(|| format!("the transition for {member} committed no root"))?;
        check_bound_root(context, current.generation, bound)?;
    }
    Ok(current)
}

enum ArtifactPlan {
    Local,
    Bound(Destination),
    BindNew { member: String, wanted: Selected },
}

fn local_destination(context: &Context, path: &str) -> Destination {
    Destination {
        base: context.workspace.clone(),
        tail: PathBuf::from(path),
        member: None,
    }
}

/// A verified root plus the remaining directory and file components; the
/// latter are all opened relative to the root without following symlinks.
struct Destination {
    base: PathBuf,
    tail: PathBuf,
    member: Option<String>,
}

fn destination(
    context: &Context,
    receipt: Option<&Receipt>,
    path: &str,
) -> Result<Destination, String> {
    match plan_artifact(context, receipt, path)? {
        ArtifactPlan::Local => Ok(local_destination(context, path)),
        ArtifactPlan::Bound(destination) => Ok(destination),
        ArtifactPlan::BindNew { member, .. } => Err(format!(
            "the output member {member:?} is not bound to an owned root; run `oxide outputs adopt`"
        )),
    }
}

fn plan_artifact(
    context: &Context,
    receipt: Option<&Receipt>,
    path: &str,
) -> Result<ArtifactPlan, String> {
    let (Some(rest), Some(receipt)) = (path.strip_prefix("target/"), receipt) else {
        return Ok(ArtifactPlan::Local);
    };
    match receipt.state {
        ReceiptState::Committed => {}
        ReceiptState::Detached => return Ok(ArtifactPlan::Local),
        ReceiptState::Prepared | ReceiptState::Pruned => {
            return Err(
                "the owned-output receipt needs recovery; run `oxide outputs adopt`".to_owned(),
            );
        }
    }
    let (member, tail) = if receipt.layout() == LayoutKind::WholeTarget {
        (MEMBER, rest)
    } else {
        let Some((member, tail)) = profile_path(rest) else {
            return Ok(ArtifactPlan::Local);
        };
        (member, tail)
    };
    let link = link_path(&context.workspace, member);
    let relative_parent = link
        .parent()
        .and_then(|parent| parent.strip_prefix(&context.workspace).ok())
        .unwrap_or_else(|| Path::new(""));
    check_real_ancestors(&context.workspace, relative_parent)?;
    let owned = receipt.selected_for(member);
    if receipt.layout() == LayoutKind::Profile {
        let declaration = Declaration::new([Member::parse(member)?])?;
        let plan =
            super::planned_destination(context.control(), &context.workspace, &declaration, None)?;
        let wanted = plan.as_ref().and_then(super::Plan::selected);
        let state = super::root::link_state(&link, &context.workspace, &context.checkout_id)?;
        return match (owned, wanted) {
            (Some(committed), Some(wanted)) if committed.same_place(wanted) => {
                check_bound_root(context, receipt.generation, committed)?;
                let expected = member_destination(committed.root(), member);
                if state != TargetState::OwnedLink(expected) {
                    return Err(format!(
                        "{} does not resolve to its committed output root; run `oxide outputs adopt`",
                        link.display()
                    ));
                }
                Ok(ArtifactPlan::Bound(Destination {
                    base: committed.root().to_path_buf(),
                    tail: Path::new(member).join(tail),
                    member: Some(member.to_owned()),
                }))
            }
            (Some(_), _) => Err(format!(
                "the output member {member:?} needs a different placement; bind it with a local Oxide command first"
            )),
            (None, None) => {
                if matches!(
                    state,
                    TargetState::OwnedLink(_) | TargetState::Dangling(_) | TargetState::Foreign
                ) {
                    return Err(format!(
                        "{} is {}, not recorded in this checkout's owned-output receipt; remove it or run `oxide outputs adopt`",
                        link.display(),
                        state.label()
                    ));
                }
                Ok(ArtifactPlan::Local)
            }
            (None, Some(wanted)) => {
                if state != TargetState::Missing {
                    return Err(format!(
                        "{} is {}, not recorded in this checkout's owned-output receipt; remove it or run `oxide outputs adopt`",
                        link.display(),
                        state.label()
                    ));
                }
                let committed_root = receipt
                    .links()
                    .iter()
                    .filter_map(|placement| placement.selected_ref())
                    .any(|selected| {
                        selected.root == wanted.root
                            && selected.kind == wanted.kind
                            && selected.volume_uuid == wanted.volume_uuid
                            && selected.nonce() == wanted.nonce()
                    });
                if committed_root || read_marker(wanted.root()).is_ok() {
                    check_bound_root(context, receipt.generation, wanted)?;
                }
                Ok(ArtifactPlan::BindNew {
                    member: member.to_owned(),
                    wanted: wanted.clone(),
                })
            }
        };
    }
    let Some(owned) = owned else {
        return Ok(ArtifactPlan::Local);
    };
    check_bound_root(context, receipt.generation, owned)?;
    let expected = member_destination(owned.root(), member);
    // The receipt and the live link must agree. A missing link cannot
    // authorize a write to the root it used to select.
    if super::root::link_state(&link, &context.workspace, &context.checkout_id)?
        != TargetState::OwnedLink(expected)
    {
        return Err(format!(
            "{} does not resolve to its committed output root; run `oxide outputs adopt`",
            link.display()
        ));
    }
    Ok(ArtifactPlan::Bound(Destination {
        base: owned.root().to_path_buf(),
        tail: PathBuf::from(tail),
        member: Some(member.to_owned()),
    }))
}

fn profile_path(rest: &str) -> Option<(&str, &str)> {
    let (first, after) = rest.split_once('/')?;
    if matches!(first, "debug" | "release") {
        return (!after.is_empty()).then_some((first, after));
    }
    let (profile, tail) = after.split_once('/')?;
    if !matches!(profile, "debug" | "release") || tail.is_empty() {
        return None;
    }
    let member = &rest[..=first.len() + profile.len()];
    Member::parse(member).is_ok().then_some((member, tail))
}

fn stage(
    destination: &Destination,
    artifact: &ReturnedArtifact<'_>,
    run_result: Option<&Path>,
    index: usize,
) -> io::Result<Staged> {
    let parent = destination.tail.parent().ok_or_else(invalid_path)?;
    let name = destination.tail.file_name().ok_or_else(invalid_path)?;
    let mut directory = open_absolute(&destination.base)?;
    let device = directory.identity()?.0;
    let mut current = destination.base.clone();
    for component in parent.components() {
        let Component::Normal(name) = component else {
            return Err(invalid_path());
        };
        current.push(name);
        directory = directory.ensure_dir(name).map_err(|error| {
            io::Error::new(
                error.kind(),
                non_directory_message(&directory, name, &current, &error),
            )
        })?;
        if directory.identity()?.0 != device {
            return Err(io::Error::other("output path crosses into another device"));
        }
    }
    if let Some(record) = run_result {
        if let (Some(record_parent), Some(record_name)) = (record.parent(), record.file_name()) {
            // Compare directory identities so an alias through an owned link
            // or a symlink in the caller's result path cannot overwrite a binary.
            if name.eq_ignore_ascii_case(record_name)
                && Dir::open(
                    record_parent
                        .canonicalize()
                        .unwrap_or_else(|_| record_parent.to_path_buf())
                        .as_path(),
                )
                .and_then(|parent| parent.identity())
                .is_ok_and(|other| directory.identity().is_ok_and(|id| id == other))
            {
                return Err(io::Error::other("--run-result names this artifact"));
            }
        }
    }
    let target_path = current.join(name);
    replaceable(&directory, name, &target_path)?;
    let temporary = OsString::from(format!(
        ".oxide-return-{}-{}-{index}",
        std::process::id(),
        crate::process::now_ms()
    ));
    let mut output = directory.create_file(&temporary)?;
    let staged = Staged {
        directory,
        temporary,
        name: name.to_owned(),
        target_path,
    };
    io::copy(&mut File::open(artifact.staged)?, &mut output)?;
    output.set_permissions(Permissions::from_mode(if artifact.executable {
        0o755
    } else {
        0o644
    }))?;
    Ok(staged)
}

fn check_real_ancestors(workspace: &Path, relative_parent: &Path) -> Result<(), String> {
    let mut directory = open_absolute(workspace).map_err(|error| error.to_string())?;
    let mut current = workspace.to_path_buf();
    for component in relative_parent.components() {
        let Component::Normal(name) = component else {
            return Err("invalid output path".to_owned());
        };
        current.push(name);
        match directory.open_dir(name) {
            Ok(next) => directory = next,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(non_directory_message(&directory, name, &current, &error)),
        }
    }
    Ok(())
}

fn open_absolute(path: &Path) -> io::Result<Dir> {
    let mut components = path.components();
    if components.next() != Some(Component::RootDir) {
        return Err(invalid_path());
    }
    let mut directory = Dir::open(Path::new("/"))?;
    let mut current = PathBuf::from("/");
    for component in components {
        let Component::Normal(name) = component else {
            return Err(invalid_path());
        };
        current.push(name);
        directory = directory.open_dir(name).map_err(|error| {
            io::Error::new(
                error.kind(),
                non_directory_message(&directory, name, &current, &error),
            )
        })?;
    }
    Ok(directory)
}

fn non_directory_message(parent: &Dir, name: &OsStr, path: &Path, error: &io::Error) -> String {
    match parent.entry(name) {
        Ok(entry) if entry.symlink => format!(
            "{} is a symlink Oxide does not own; remove it or restore a real directory",
            path.display()
        ),
        Ok(entry) if !entry.dir => format!(
            "{} is not a directory; remove it or restore a real directory",
            path.display()
        ),
        _ => format!("cannot open {}: {error}", path.display()),
    }
}

fn invalid_path() -> io::Error {
    io::Error::other("invalid output path")
}

fn replaceable(directory: &Dir, name: &OsStr, path: &Path) -> io::Result<()> {
    match directory.entry(name) {
        Ok(entry) if entry.regular => Ok(()),
        Ok(entry) if entry.symlink => Err(io::Error::other(format!(
            "{} is a symlink Oxide does not own; remove it before publishing",
            path.display()
        ))),
        Ok(_) => Err(io::Error::other(format!(
            "{} is not a regular file",
            path.display()
        ))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

struct Staged {
    directory: Dir,
    temporary: OsString,
    name: OsString,
    target_path: PathBuf,
}

impl Staged {
    fn commit(self) -> io::Result<()> {
        replaceable(&self.directory, &self.name, &self.target_path)?;
        self.directory.rename(&self.temporary, &self.name)
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        let _ = self.directory.remove(&self.temporary, false);
    }
}
