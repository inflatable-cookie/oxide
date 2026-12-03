//! The source a run verifies: HEAD plus the working changes, as a Git tree.
//!
//! The tree is written through a private copy of the index, so the caller's
//! index is never touched. The only thing added to the repository is the loose
//! objects `git add` writes.

use super::submodule;
use sha2::{Digest, Sha256};
use std::ffi::OsStr;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

const LFS_POINTER: &str = "version https://git-lfs.github.com/spec/v1";
/// Barge treats only a file this small as a possible LFS pointer.
const LFS_POINTER_BYTES: u64 = 1024;

/// What the source must satisfy.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Purpose {
    /// A platform request: Barge runs no Git LFS, and its submodules are checked
    /// out only when `submodule::check` accepts them.
    Platform,
    /// Evidence for a local run, which may use anything the checkout holds.
    Record,
}

#[derive(Debug, Eq, PartialEq)]
pub(super) enum SnapshotError {
    Refused(String),
    Failed(String),
}

impl fmt::Display for SnapshotError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused(reason) => write!(formatter, "{reason}; run without a platform"),
            Self::Failed(error) => formatter.write_str(error),
        }
    }
}

impl From<String> for SnapshotError {
    fn from(error: String) -> Self {
        Self::Failed(error)
    }
}

#[derive(Debug)]
pub(super) struct Snapshot {
    /// The `origin` URL when it names a server, else the repository identity.
    pub(super) repo: String,
    /// HEAD's commit.
    pub(super) base: String,
    /// The tree of HEAD plus tracked changes and untracked, non-ignored files.
    pub(super) tree: String,
    /// The binary diff from `base` to `tree`; `None` for a clean checkout.
    pub(super) patch: Option<Patch>,
    /// Whether the final tree records submodules. A platform snapshot has
    /// checked each one is ready to travel; a record snapshot never checks.
    pub(super) submodules: bool,
}

/// A patch file that lives as long as its snapshot.
#[derive(Debug)]
pub(super) struct Patch {
    pub(super) path: PathBuf,
    pub(super) digest: String,
    _scratch: Scratch,
}

/// A private directory for the temporary index and the patch.
#[derive(Debug)]
struct Scratch(PathBuf);

impl Scratch {
    fn create(root: &Path) -> Result<Self, String> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        // A temporary directory inside the checkout would join its own tree.
        let mut parent = std::env::temp_dir();
        if parent
            .canonicalize()
            .is_ok_and(|parent| parent.starts_with(root))
        {
            parent = PathBuf::from(line(root, None, &["rev-parse", "--absolute-git-dir"])?);
        }
        let name = format!(
            "oxide-source-{}-{}-{}",
            std::process::id(),
            crate::process::now_ms(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let path = parent.join(name);
        std::os::unix::fs::DirBuilderExt::mode(&mut std::fs::DirBuilder::new(), 0o700)
            .create(&path)
            .map_err(|error| format!("cannot create {}: {error}", path.display()))?;
        Ok(Self(path))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The canonical work-tree root containing `directory`.
pub(super) fn root(directory: &Path) -> Result<PathBuf, String> {
    let top = line(directory, None, &["rev-parse", "--show-toplevel"]).map_err(|error| {
        format!("a platform run or run result needs a Git checkout with a commit: {error}")
    })?;
    PathBuf::from(&top)
        .canonicalize()
        .map_err(|error| format!("cannot resolve the checkout {top}: {error}"))
}

/// The uploaded tree, read through Git: what the machine will see. A file the
/// checkout ignores is not in it, so the machine does not see it either.
pub(super) struct Tree<'a> {
    root: &'a Path,
    id: &'a str,
}

impl<'a> Tree<'a> {
    pub(super) fn new(root: &'a Path, id: &'a str) -> Self {
        Self { root, id }
    }

    /// Whether the tree holds `path` as an entry.
    pub(super) fn holds(&self, path: &str) -> Result<bool, String> {
        let listed = git(
            self.root,
            None,
            &["ls-tree", "-z", "--name-only", self.id, "--", path],
        )?;
        Ok(listed
            .split(|byte| *byte == 0)
            .any(|name| name == path.as_bytes()))
    }

    /// Every `Cargo.toml` the tree holds, at any depth, relative to its root.
    pub(super) fn manifests(&self) -> Result<Vec<String>, String> {
        let listed = git(
            self.root,
            None,
            &["ls-tree", "-r", "-z", "--name-only", self.id],
        )?;
        Ok(listed
            .split(|byte| *byte == 0)
            .filter_map(|name| std::str::from_utf8(name).ok())
            .filter(|name| *name == "Cargo.toml" || name.ends_with("/Cargo.toml"))
            .map(str::to_owned)
            .collect())
    }

    /// The text of the file at `path`, or `None` when the tree does not hold it.
    pub(super) fn text(&self, path: &str) -> Result<Option<String>, String> {
        if !self.holds(path)? {
            return Ok(None);
        }
        let object = format!("{}:{path}", self.id);
        let bytes = git(self.root, None, &["cat-file", "blob", object.as_str()])?;
        String::from_utf8(bytes)
            .map(Some)
            .map_err(|_| format!("{path} in the upload is not UTF-8"))
    }
}

pub(super) fn snapshot(root: &Path, purpose: Purpose) -> Result<Snapshot, SnapshotError> {
    let base = line(root, None, &["rev-parse", "--verify", "HEAD^{commit}"])
        .map_err(|error| format!("the checkout has no commit to run from: {error}"))?;
    let base_tree = line(root, None, &["rev-parse", "--verify", "HEAD^{tree}"])?;
    let scratch = Scratch::create(root)?;
    let index = scratch.0.join("index");
    copy_index(root, &index)?;
    watch_every_file(root, &index)?;
    // Before `add -A`, which would record each submodule's current HEAD as its
    // gitlink and so hide a mismatch with the commit the caller's index names.
    let recorded = match purpose {
        Purpose::Platform => submodule::check_recorded(root, &index)?,
        Purpose::Record => Vec::new(),
    };
    git(
        root,
        Some(&index),
        &["-c", "advice.addEmbeddedRepo=false", "add", "-A"],
    )?;
    // After it: an embedded repository `add` picked up is a gitlink too.
    let submodules = match purpose {
        Purpose::Platform => submodule::check_final(root, &index, &recorded)?,
        Purpose::Record => false,
    };
    if purpose == Purpose::Platform {
        refuse_unsupported(root, &index)?;
    }
    let tree = line(root, Some(&index), &["write-tree"])?;
    let patch = if tree == base_tree {
        None
    } else {
        let path = scratch.0.join("source.patch");
        let mut output = std::ffi::OsString::from("--output=");
        output.push(&path);
        git(
            root,
            None,
            &[
                OsStr::new("diff-tree"),
                OsStr::new("-r"),
                OsStr::new("-p"),
                OsStr::new("--binary"),
                OsStr::new("--full-index"),
                OsStr::new("--no-ext-diff"),
                OsStr::new("--no-textconv"),
                OsStr::new("--no-color"),
                output.as_os_str(),
                OsStr::new(&base_tree),
                OsStr::new(&tree),
            ],
        )?;
        let digest = digest(&path)?;
        Some(Patch {
            path,
            digest,
            _scratch: scratch,
        })
    };
    Ok(Snapshot {
        repo: repository(root),
        base,
        tree,
        patch,
        submodules,
    })
}

/// Start from the caller's index, so staged files stay tracked and a sparse
/// checkout keeps its absent files. The copy keeps the index's modification
/// time: Git compares it with file times to catch same-instant edits.
fn copy_index(root: &Path, copy: &Path) -> Result<(), String> {
    let source = PathBuf::from(line(
        root,
        None,
        &["rev-parse", "--path-format=absolute", "--git-path", "index"],
    )?);
    let failed = |error: std::io::Error| format!("cannot copy the Git index: {error}");
    let modified = match std::fs::metadata(&source) {
        Ok(metadata) => metadata.modified().map_err(failed)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            git(root, Some(copy), &["read-tree", "HEAD"])?;
            return Ok(());
        }
        Err(error) => return Err(failed(error)),
    };
    std::fs::copy(&source, copy).map_err(failed)?;
    std::fs::File::options()
        .write(true)
        .open(copy)
        .and_then(|file| file.set_modified(modified))
        .map_err(failed)
}

/// Clear the private index's "assume unchanged" and present "skip worktree"
/// marks, which would otherwise hide a real working change from `git add`.
fn watch_every_file(root: &Path, index: &Path) -> Result<(), String> {
    let listing = git(root, Some(index), &["ls-files", "-v", "-z"])?;
    let mut assumed = Vec::new();
    let mut skipped = Vec::new();
    for entry in listing.split(|byte| *byte == 0) {
        let [tag, b' ', path @ ..] = entry else {
            continue;
        };
        let mut marked = Vec::new();
        if tag.is_ascii_lowercase() {
            marked.push(&mut assumed);
        }
        let on_disk = || {
            use std::os::unix::ffi::OsStrExt;
            root.join(OsStr::from_bytes(path))
                .symlink_metadata()
                .is_ok()
        };
        if tag.eq_ignore_ascii_case(&b'S') && on_disk() {
            marked.push(&mut skipped);
        }
        for list in marked {
            list.extend_from_slice(path);
            list.push(0);
        }
    }
    for (flag, paths) in [
        ("--no-assume-unchanged", assumed),
        ("--no-skip-worktree", skipped),
    ] {
        if !paths.is_empty() {
            let mut command = command(root, Some(index));
            command.args(["update-index", flag, "-z", "--stdin"]);
            finish(crate::budget::output_with_stdin(&mut command, paths), &[0])?;
        }
    }
    Ok(())
}

/// Barge refuses Git LFS on the machine; say so before asking it for one.
fn refuse_unsupported(root: &Path, index: &Path) -> Result<(), SnapshotError> {
    let refused = |what: &str, path: &[u8]| {
        SnapshotError::Refused(format!(
            "remote runs do not support {what} ({})",
            crate::config::bounded(&String::from_utf8_lossy(path))
        ))
    };
    let filtered = git(
        root,
        Some(index),
        &["ls-files", "-z", "--", ":(attr:filter=lfs)"],
    )?;
    if let Some(path) = filtered
        .split(|byte| *byte == 0)
        .find(|path| !path.is_empty())
    {
        return Err(refused("Git LFS", path));
    }
    // A committed pointer without its attribute is refused by Barge too.
    let mut search = command(root, Some(index));
    search.args(["grep", "--cached", "-l", "-z", "-F", "-e", LFS_POINTER]);
    let found = finish(crate::budget::output(&mut search), &[0, 1])?;
    for path in found
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
    {
        use std::os::unix::ffi::OsStrExt;
        let mut object = std::ffi::OsString::from(":");
        object.push(OsStr::from_bytes(path));
        let size = git(
            root,
            Some(index),
            &[OsStr::new("cat-file"), OsStr::new("-s"), object.as_os_str()],
        )?;
        let small = String::from_utf8_lossy(&size)
            .trim()
            .parse::<u64>()
            .is_ok_and(|size| size <= LFS_POINTER_BYTES);
        if small
            && git(
                root,
                Some(index),
                &[
                    OsStr::new("cat-file"),
                    OsStr::new("blob"),
                    object.as_os_str(),
                ],
            )?
            .starts_with(LFS_POINTER.as_bytes())
        {
            return Err(refused("Git LFS", path));
        }
    }
    Ok(())
}

/// A name for the repository that carries no local path: Barge keys its mirror
/// and warm slots by it.
pub(super) fn repository(root: &Path) -> String {
    let origin = line(root, None, &["config", "--get", "remote.origin.url"]).ok();
    if let Some(origin) = origin.filter(|origin| names_a_server(origin)) {
        return crate::identity::normalize_origin(&origin);
    }
    match crate::identity::Identity::infer(root) {
        git @ crate::identity::Identity::Git { .. } => git.key(),
        other => format!("oxide:{}", crate::identity::digest(&other.key())),
    }
}

/// A `scheme://host` URL other than `file:`, or the `user@host:path` form.
fn names_a_server(origin: &str) -> bool {
    match origin.split_once("://") {
        Some((scheme, _)) => !scheme.eq_ignore_ascii_case("file"),
        None => origin
            .split_once(':')
            .is_some_and(|(host, _)| host.contains('@') && !host.contains('/')),
    }
}

fn digest(path: &Path) -> Result<String, String> {
    let bytes =
        std::fs::read(path).map_err(|error| format!("cannot read the source patch: {error}"))?;
    let mut digest = String::from("sha256:");
    for byte in Sha256::digest(&bytes) {
        digest.push_str(&format!("{byte:02x}"));
    }
    Ok(digest)
}

fn command(directory: &Path, index: Option<&Path>) -> Command {
    let mut command = Command::new("git");
    crate::guidance::remove_git_environment(&mut command);
    command
        .current_dir(directory)
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_TERMINAL_PROMPT", "0");
    if let Some(index) = index {
        command.env("GIT_INDEX_FILE", index);
    }
    command
}

pub(super) fn git(
    directory: &Path,
    index: Option<&Path>,
    args: &[impl AsRef<OsStr>],
) -> Result<Vec<u8>, String> {
    git_accepting(directory, index, args, &[0])
}

/// [`git`] for a command whose exit codes besides zero are answers, such as
/// `git config` reporting that no key matched.
pub(super) fn git_accepting(
    directory: &Path,
    index: Option<&Path>,
    args: &[impl AsRef<OsStr>],
    accepted: &[i32],
) -> Result<Vec<u8>, String> {
    let mut command = command(directory, index);
    command.args(args);
    finish(crate::budget::output(&mut command), accepted)
}

fn finish(
    output: std::io::Result<crate::budget::Output>,
    accepted: &[i32],
) -> Result<Vec<u8>, String> {
    let output = output.map_err(|error| format!("cannot run git: {error}"))?;
    if !output
        .status
        .code()
        .is_some_and(|code| accepted.contains(&code))
    {
        return Err(format!(
            "git failed: {}",
            crate::config::bounded(String::from_utf8_lossy(&output.stderr).trim())
        ));
    }
    Ok(output.stdout)
}

/// One line of UTF-8 output.
pub(super) fn line(
    directory: &Path,
    index: Option<&Path>,
    args: &[&str],
) -> Result<String, String> {
    String::from_utf8(git(directory, index, args)?)
        .map(|text| text.trim_end_matches('\n').to_owned())
        .map_err(|_| "git answered with a path that is not UTF-8".to_owned())
}
