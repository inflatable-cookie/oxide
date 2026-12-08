//! Publish verified remote artifacts under the checkout barrier. A committed
//! link is the only authority to write to an owned root.

use super::bind::check_bound_root;
use super::receipt::{link_path, member_destination, LayoutKind, Receipt, ReceiptState};
use super::{Context, TargetState, MEMBER};
use crate::child_temp::Dir;
use crate::layout::{Declaration, Member};
use crate::store::{CheckoutCustody, Store, WaitAccounting};
use std::collections::BTreeSet;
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
    let receipt = context.receipt()?;
    let receipt = receipt.as_ref();
    let destinations = artifacts
        .iter()
        .map(|artifact| {
            destination(context, receipt, artifact.path).map_err(|error| {
                format!("artifact {:?}: cannot place output: {error}", artifact.path)
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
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
    let local = || Destination {
        base: context.workspace.clone(),
        tail: PathBuf::from(path),
        member: None,
    };
    let (Some(rest), Some(receipt)) = (path.strip_prefix("target/"), receipt) else {
        return Ok(local());
    };
    match receipt.state {
        ReceiptState::Committed => {}
        ReceiptState::Detached => return Ok(local()),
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
            return Ok(local());
        };
        (member, tail)
    };
    let owned = receipt.selected_for(member);
    if receipt.layout() == LayoutKind::Profile {
        let declaration = Declaration::new([Member::parse(member)?])?;
        let plan =
            super::planned_destination(context.control(), &context.workspace, &declaration, None)?;
        let wanted = plan.as_ref().and_then(super::Plan::selected);
        let same_place = match (owned, wanted) {
            (Some(committed), Some(wanted)) => committed.same_place(wanted),
            (None, None) => true,
            _ => false,
        };
        if !same_place {
            return Err(format!(
                "the output member {member:?} needs a different placement; bind it with a local Oxide command first"
            ));
        }
    }
    let Some(owned) = owned else {
        return Ok(local());
    };
    check_bound_root(context, receipt.generation, owned)?;
    let expected = member_destination(owned.root(), member);
    let link = link_path(&context.workspace, member);
    let parent = link.parent().ok_or("the output member has no parent")?;
    let _real_parent = open_absolute(parent)
        .map_err(|error| format!("cannot open {}: {error}", parent.display()))?;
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
    Ok(Destination {
        base: owned.root().to_path_buf(),
        tail: if member == MEMBER {
            PathBuf::from(tail)
        } else {
            Path::new(member).join(tail)
        },
        member: Some(member.to_owned()),
    })
}

fn profile_path(rest: &str) -> Option<(&str, &str)> {
    let (first, after) = rest.split_once('/')?;
    if matches!(first, "debug" | "release") {
        return Some((first, after));
    }
    let (profile, tail) = after.split_once('/')?;
    matches!(profile, "debug" | "release").then(|| (&rest[..=first.len() + profile.len()], tail))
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
    for component in parent.components() {
        let Component::Normal(name) = component else {
            return Err(invalid_path());
        };
        directory = directory.ensure_dir(name)?;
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
    replaceable(&directory, name)?;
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
    };
    io::copy(&mut File::open(artifact.staged)?, &mut output)?;
    output.set_permissions(Permissions::from_mode(if artifact.executable {
        0o755
    } else {
        0o644
    }))?;
    Ok(staged)
}

fn open_absolute(path: &Path) -> io::Result<Dir> {
    let mut components = path.components();
    if components.next() != Some(Component::RootDir) {
        return Err(invalid_path());
    }
    let mut directory = Dir::open(Path::new("/"))?;
    for component in components {
        let Component::Normal(name) = component else {
            return Err(invalid_path());
        };
        directory = directory.open_dir(name)?;
    }
    Ok(directory)
}

fn invalid_path() -> io::Error {
    io::Error::other("invalid output path")
}

fn replaceable(directory: &Dir, name: &OsStr) -> io::Result<()> {
    match directory.entry(name) {
        Ok(entry) if entry.regular => Ok(()),
        Ok(_) => Err(io::Error::other("destination is not a regular file")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

struct Staged {
    directory: Dir,
    temporary: OsString,
    name: OsString,
}

impl Staged {
    fn commit(self) -> io::Result<()> {
        replaceable(&self.directory, &self.name)?;
        self.directory.rename(&self.temporary, &self.name)
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        let _ = self.directory.remove(&self.temporary, false);
    }
}
