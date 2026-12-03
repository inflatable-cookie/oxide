//! Submodules in a platform run (oxide#415). Barge checks out each recorded
//! gitlink from the tree's `.gitmodules`, so Oxide asks for that only when every
//! submodule is ready to travel: initialised, clean and at the commit its
//! superproject records, with the same holding for its own submodules. Anything
//! else refuses before placement, naming the submodule.

use super::source::{git, line, SnapshotError};
use std::path::Path;

/// One gitlink in a repository's index: the submodule's path and commit.
struct Gitlink {
    path: String,
    commit: String,
}

/// Check the caller's index and its submodules. Runs before `add -A`, which
/// would record each submodule's current HEAD and hide a mismatch. Returns
/// whether the tree records any submodule.
pub(super) fn check(root: &Path, index: &Path) -> Result<bool, SnapshotError> {
    let links = gitlinks(root, Some(index))?;
    verify(root, "", &links)?;
    Ok(!links.is_empty())
}

/// Verify each gitlink of one repository, then the submodules inside it.
/// `prefix` is the path of the repository from the top checkout, for messages.
fn verify(directory: &Path, prefix: &str, links: &[Gitlink]) -> Result<(), SnapshotError> {
    for gitlink in links {
        let shown = if prefix.is_empty() {
            gitlink.path.clone()
        } else {
            format!("{prefix}/{}", gitlink.path)
        };
        let refuse = |why: &str| {
            SnapshotError::Refused(format!(
                "submodule {} {why}",
                crate::config::bounded(&shown)
            ))
        };
        let inside = directory.join(&gitlink.path);
        let initialised = std::fs::symlink_metadata(inside.join(".git")).is_ok()
            && std::fs::symlink_metadata(&inside).is_ok_and(|meta| meta.is_dir());
        if !initialised {
            return Err(refuse("is not initialised"));
        }
        let head = line(&inside, None, &["rev-parse", "--verify", "HEAD^{commit}"])
            .map_err(|_| refuse("is not initialised"))?;
        if head != gitlink.commit {
            return Err(refuse("is not at its recorded commit"));
        }
        verify(&inside, &shown, &gitlinks(&inside, None)?)?;
        let status = git(
            &inside,
            None,
            &[
                "--no-optional-locks",
                "status",
                "--porcelain=v1",
                "-z",
                "--ignore-submodules=none",
                "--untracked-files=all",
            ],
        )?;
        if !status.is_empty() {
            return Err(refuse("has uncommitted changes"));
        }
    }
    Ok(())
}

/// The gitlinks `git ls-files --stage` lists for `directory`'s index.
fn gitlinks(directory: &Path, index: Option<&Path>) -> Result<Vec<Gitlink>, SnapshotError> {
    let staged = git(directory, index, &["ls-files", "--stage", "-z"])?;
    let mut found = Vec::new();
    for entry in staged
        .split(|byte| *byte == 0)
        .filter(|entry| entry.starts_with(b"160000 "))
    {
        let entry = std::str::from_utf8(entry)
            .map_err(|_| SnapshotError::Refused("a submodule path is not UTF-8".to_owned()))?;
        let unreadable =
            || SnapshotError::Failed("git printed an unreadable index entry".to_owned());
        let (meta, path) = entry.split_once('\t').ok_or_else(unreadable)?;
        let fields: Vec<&str> = meta.split(' ').collect();
        let (commit, stage) = match fields.as_slice() {
            [_mode, commit, stage] => (*commit, *stage),
            _ => return Err(unreadable()),
        };
        if stage != "0" {
            return Err(SnapshotError::Refused(format!(
                "submodule {} is unmerged",
                crate::config::bounded(path)
            )));
        }
        found.push(Gitlink {
            path: path.to_owned(),
            commit: commit.to_owned(),
        });
    }
    Ok(found)
}
