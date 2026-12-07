//! Oxide's retention policy for roots already owned by Barge.

use super::{
    apply_plan, checkout_volume_uuid, evict_barge, hex64, output_account, output_area_config,
    output_roots, pin_record_exists, registry_dir, require_ready, retired, sync_directory,
    Coverage, Disposition, PlannedRoot, Preview, Registered, Registry, RootKey, Row, REGISTRY_FILE,
};
use crate::outputs::{self, Receipt, RootKind, Selected};
use crate::process;
use crate::removable::Registration;
use crate::store::{self, Store};
use oxide_storage::storage::Storage;
use serde::{Deserialize, Serialize};
use std::cell::{OnceCell, RefCell};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const DAY_MS: u64 = 86_400_000;
const MAX_ACCOUNTS: usize = 16_384;
const MAX_ROOTS: usize = 32_768;
/// Roots one automatic pass may plan, and therefore roots it may evict.
const AUTO_BATCH: usize = 64;
const AUTO_TIME: Duration = Duration::from_secs(30);
/// The automatic pass's preview window. Explicit previews run until they have
/// examined every candidate instead of sharing this bound.
const AUTO_PREVIEW_TIME: Duration = Duration::from_secs(10);
const AUTO_INTERVAL: Duration = Duration::from_hours(1);
const WORKER: &str = "__oxide-expire-outputs";
const STAMP: &str = ".expiry-attempt.lock";
// Dot-prefixed like the attempt stamp and recovery records: the registry seed
// reads every other `*.json` in this directory as a receipt stub.
const CURSOR_FILE: &str = ".prune-cursor.json";
const CURSOR_VERSION: &str = "oxide.outputs.prune-cursor/1";
const CURSOR_BYTES: u64 = 4 * 1024;
const RECOVERY_ROOTS: usize = 32;
const RECOVERY_BYTES: u64 = 128 * 1024;

#[derive(Clone, Copy)]
pub(super) struct Policy {
    pub(super) ttl_days: u32,
    pub(super) now_ms: u64,
}

impl Policy {
    pub(super) fn current(ttl_days: u32) -> Self {
        Self {
            ttl_days,
            now_ms: process::now_ms(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(super) enum Reason {
    CheckoutGone,
    IdleTtl,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Proof {
    pub reason: Reason,
    pub marker_sha256: String,
    pub root_dev: u64,
    pub root_ino: u64,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Checkout {
    Gone,
    Present,
    Unknown,
}

/// A preview pass's memory of facts that belong to a location rather than a
/// root: the removable registration and each checkout's state. Both were read
/// once per root before; on a slow volume that dominated a pass. `evict` reads
/// its own, so a decision taken under the locks never reuses a pass's answer.
pub(super) struct Lookups<'a> {
    control: &'a Path,
    registration: OnceCell<Result<Option<Registration>, String>>,
    checkouts: RefCell<HashMap<(PathBuf, Option<String>), Checkout>>,
}

impl<'a> Lookups<'a> {
    pub(super) fn new(control: &'a Path) -> Self {
        Self {
            control,
            registration: OnceCell::new(),
            checkouts: RefCell::new(HashMap::new()),
        }
    }

    /// The pass's one read of the removable registration. An unreadable
    /// registration stays an error, so a root it might have described is kept
    /// instead of being judged against the default layout.
    fn registered(&self) -> Result<Registered<'_>, String> {
        let registration = self
            .registration
            .get_or_init(|| crate::removable::read_registration(self.control));
        match registration {
            Ok(registration) => Ok(Registered::Known(registration.as_ref())),
            Err(error) => Err(error.clone()),
        }
    }

    fn checkout(&self, path: &Path, uuid: Option<&str>) -> Checkout {
        let key = (path.to_path_buf(), uuid.map(str::to_owned));
        if let Some(state) = self.checkouts.borrow().get(&key) {
            return *state;
        }
        let state = checkout_state(path, uuid);
        self.checkouts.borrow_mut().insert(key, state);
        state
    }
}

/// Already released, indexed Barge roots predate this retention policy.
/// Older rows without a volume UUID can still be used when their checkout
/// is present. They cannot establish that a checkout disappeared.
pub(super) fn released_checkout_known(row: &Row, lookups: &Lookups<'_>) -> bool {
    match row.checkout_volume_uuid.as_deref() {
        Some(uuid) => lookups.checkout(&row.checkout, Some(uuid)) != Checkout::Unknown,
        None => fs::symlink_metadata(&row.checkout).is_ok_and(|meta| meta.is_dir()),
    }
}

/// An opened ancestor on the recorded volume establishes the location for a
/// missing entry. Recheck its identity so replacement cannot look like absence.
fn checkout_state(path: &Path, uuid: Option<&str>) -> Checkout {
    let Some(uuid) = uuid else {
        return Checkout::Unknown;
    };
    if !outputs::safe_absolute(path) {
        return Checkout::Unknown;
    }
    let mut entry = path;
    let (parent, directory) = loop {
        let Some(parent) = entry.parent() else {
            return Checkout::Unknown;
        };
        match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(parent)
        {
            Ok(directory) => break (parent, directory),
            Err(error) if error.kind() == ErrorKind::NotFound => entry = parent,
            Err(_) => return Checkout::Unknown,
        }
    };
    // O_NOFOLLOW covers the final component; canonicalization also rejects
    // symlinks in earlier components of the path to the held directory.
    if !fs::canonicalize(parent).is_ok_and(|actual| actual == parent) {
        return Checkout::Unknown;
    }
    let same_volume =
        |actual: Option<String>| actual.is_some_and(|actual| actual.eq_ignore_ascii_case(uuid));
    if !same_volume(oxide_storage::storage::containing_volume_uuid(&directory)) {
        return Checkout::Unknown;
    }
    let state = match checkout_entry(&directory, entry) {
        Err(error) if error.kind() == ErrorKind::NotFound => Checkout::Gone,
        Ok(true) if entry == path && same_volume(checkout_volume_uuid(path)) => Checkout::Present,
        _ => Checkout::Unknown,
    };
    match (directory.metadata(), fs::symlink_metadata(parent)) {
        (Ok(held), Ok(current))
            if current.is_dir()
                && (held.dev(), held.ino()) == (current.dev(), current.ino())
                && fs::canonicalize(parent).is_ok_and(|actual| actual == parent) =>
        {
            state
        }
        _ => Checkout::Unknown,
    }
}

#[allow(unsafe_code, reason = "Looks up one directory entry with fstatat")]
fn checkout_entry(parent: &File, path: &Path) -> std::io::Result<bool> {
    use std::ffi::CString;
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;

    let name = path.file_name().ok_or(ErrorKind::InvalidInput)?;
    let name = CString::new(name.as_bytes()).map_err(|_| ErrorKind::InvalidInput)?;
    let mut info = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: the name, directory descriptor and output buffer are live.
    let status = unsafe {
        libc::fstatat(
            parent.as_raw_fd(),
            name.as_ptr(),
            info.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if status != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: fstatat filled the buffer on success.
    Ok(unsafe { info.assume_init() }.st_mode & libc::S_IFMT == libc::S_IFDIR)
}

/// Each private output account belongs to one area parent. Enumerating those
/// accounts finds marker-owned roots even when the registry stopped growing.
fn areas<'a>(
    control: &'a Path,
    pass: &'a Pass<'_>,
) -> impl Iterator<Item = (PathBuf, barge::Area)> + 'a {
    fs::read_dir(control.join("output-storage"))
        .into_iter()
        .flatten()
        .take(MAX_ACCOUNTS)
        .flatten()
        .take_while(move |_| !pass.spent())
        .filter(|entry| {
            entry.file_name().to_str().is_some_and(hex64)
                && entry.file_type().is_ok_and(|kind| kind.is_dir())
        })
        .flat_map(move |entry| {
            let account = entry.path();
            Storage::open_read_only(&account)
                .and_then(|storage| storage.areas())
                .unwrap_or_default()
                .into_iter()
                .filter_map(move |area| {
                    let volume = area.volume().spec();
                    let folder = area.record().folder.as_deref()?;
                    let parent = volume.mount.join(folder);
                    (area.key().label() == "oxide/outputs"
                        && volume.root_dir.is_empty()
                        && area.record().absent == barge::Absent::Fail
                        && oxide_storage::volume::relative_components(folder).is_ok()
                        && output_account(control, &parent) == account
                        && fs::canonicalize(&parent).is_ok_and(|actual| actual == parent))
                    .then_some((parent, area))
                })
        })
}

struct Owner {
    marker: outputs::Marker,
    checkout_uuid: Option<String>,
    digest: String,
    dev: u64,
    ino: u64,
}

fn owner(path: &Path, id: &str, rows: &[&Row]) -> Option<Owner> {
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.is_dir() {
        return None;
    }
    // One read supplies both the parsed marker and the digest the plan carries.
    let read = outputs::read_prune_marker(path).ok()?;
    let marker = read.marker;
    if !outputs::safe_absolute(&marker.checkout)
        || crate::identity::digest(&marker.checkout.to_string_lossy()) != marker.checkout_id
    {
        return None;
    }
    let mut checkout_uuid = marker.checkout_volume_uuid.clone();
    for row in rows {
        if !marker.is_owned_by(&row.checkout, &row.checkout_id)
            || row.root_kind != marker.kind()
            || row.volume_uuid.as_deref() != marker.volume_uuid()
            || row
                .nonce
                .as_deref()
                .is_some_and(|nonce| Some(nonce) != marker.nonce())
            || row
                .barge_id
                .as_deref()
                .is_some_and(|recorded| recorded != id)
            || row.root_dev.is_some_and(|dev| dev != meta.dev())
            || row.root_ino.is_some_and(|ino| ino != meta.ino())
            || row
                .marker_digest
                .as_ref()
                .is_some_and(|recorded| recorded != &read.digest)
        {
            return None;
        }
        if let Some(uuid) = &row.checkout_volume_uuid {
            if checkout_uuid
                .as_ref()
                .is_some_and(|known| !known.eq_ignore_ascii_case(uuid))
            {
                return None;
            }
            checkout_uuid = Some(uuid.clone());
        }
    }
    Some(Owner {
        marker,
        checkout_uuid,
        digest: read.digest,
        dev: meta.dev(),
        ino: meta.ino(),
    })
}

impl Owner {
    fn state(&self, lookups: &Lookups<'_>) -> Checkout {
        lookups.checkout(&self.marker.checkout, self.checkout_uuid.as_deref())
    }

    fn receipt(&self, control: &Path) -> Result<Option<Receipt>, String> {
        outputs::read_receipt_for_prune(control, &self.marker.checkout, &self.marker.checkout_id)
    }

    fn matches_area(
        &self,
        control: &Path,
        root: &Path,
        area: &barge::Area,
        lookups: &Lookups<'_>,
    ) -> bool {
        let selected = Selected {
            kind: self.marker.kind(),
            root: root.to_path_buf(),
            volume_uuid: self.marker.volume_uuid().map(str::to_owned),
            nonce: self.marker.nonce().map(str::to_owned),
            generation: self.marker.generation(),
        };
        let Ok((_, config)) = lookups
            .registered()
            .and_then(|registered| output_area_config(control, &selected, registered))
        else {
            return false;
        };
        let volume = area.volume().spec();
        let local = root.parent() == Some(self.marker.checkout.join(outputs::LOCAL_DIR).as_path());
        (selected.kind() != RootKind::Local || local)
            && config.mount == volume.mount
            && area.record().folder.as_deref() == Some(config.folder.as_str())
            && config
                .uuid
                .as_ref()
                .is_none_or(|uuid| uuid.eq_ignore_ascii_case(&volume.uuid))
    }
}

/// A pending transition in a live checkout never loses its source or
/// destination underneath replay.
fn receipt_allows_expiry(receipt: Option<&Receipt>, path: &Path) -> bool {
    receipt.is_none_or(|receipt| {
        !receipt
            .links()
            .iter()
            .any(|placement| placement.prepared_ref().is_some())
            && receipt
                .reserved()
                .is_none_or(|reserved| reserved.root != path)
    })
}

fn reason(
    control: &Path,
    owner: &Owner,
    root: &barge::Root,
    policy: Policy,
    lookups: &Lookups<'_>,
) -> Option<Reason> {
    match owner.state(lookups) {
        Checkout::Gone => Some(Reason::CheckoutGone),
        Checkout::Present => {
            if !receipt_allows_expiry(owner.receipt(control).ok()?.as_ref(), &root.path) {
                return None;
            }
            let last = oxide_storage::storage::output_last_use(root).ok()?;
            (last.checked_add(u64::from(policy.ttl_days) * DAY_MS)? <= policy.now_ms)
                .then_some(Reason::IdleTtl)
        }
        Checkout::Unknown => None,
    }
}

fn rows_by_root(registry: &Registry) -> HashMap<&Path, Vec<&Row>> {
    let mut by_root: HashMap<&Path, Vec<&Row>> = HashMap::new();
    for row in &registry.rows {
        by_root.entry(&row.root).or_default().push(row);
    }
    by_root
}

/// One preview pass: where it resumes, how long it may run and how many roots it
/// may examine. Production measures the wall clock; tests supply a clock they
/// control, so a pass cut short by its deadline is reproducible.
pub(super) struct Pass<'a> {
    /// Stop examining once this instant is reached.
    deadline: Instant,
    /// Stop examining after this many candidates. `None` examines every one.
    root_limit: Option<usize>,
    /// Stop once this many roots are planned, which bounds the evictions a pass
    /// may start. `None` plans every eligible root it examines.
    plan_limit: Option<usize>,
    /// Resume after this position in the scan order; `None` starts at the top.
    resume_after: Option<RootKey>,
    /// A test clock; production uses [`Instant::now`].
    clock: Option<&'a dyn Fn() -> Instant>,
}

impl Pass<'_> {
    /// A pass bounded only by its deadline, starting at the first candidate. An
    /// explicit preview uses it so an operator always sees every candidate.
    pub(super) fn until(deadline: Instant) -> Self {
        Self {
            deadline,
            root_limit: None,
            plan_limit: None,
            resume_after: None,
            clock: None,
        }
    }

    fn now(&self) -> Instant {
        self.clock.map_or_else(Instant::now, |clock| clock())
    }

    fn spent(&self) -> bool {
        self.now() >= self.deadline
    }
}

/// A listed root that needs examination, and which area listed it.
struct Candidate {
    area: usize,
    listed: barge::RootInfo,
}

/// Preview the roots this pass may expire. The pass lists every output area
/// first, then examines candidates from its resume point in a stable
/// `(path, id)` order, wrapping once, so bounded passes cover different roots and
/// a full cycle reaches every one.
pub(super) fn preview(
    control: &Path,
    registry: &Registry,
    policy: Policy,
    pass: &Pass<'_>,
) -> Preview {
    let by_root = rows_by_root(registry);
    let lookups = Lookups::new(control);
    let mut inventory = Vec::new();
    let mut candidates = Vec::new();
    let mut inventory_complete = true;
    'areas: for (parent, area) in areas(control, pass) {
        if pass.spent() {
            inventory_complete = false;
            break;
        }
        let index = inventory.len();
        inventory.push((parent, area));
        let Ok(listed) = output_roots(&inventory[index].1) else {
            continue;
        };
        for listed in listed {
            if candidates.len() >= MAX_ROOTS {
                inventory_complete = false;
                break 'areas;
            }
            if listed.held || listed.path.parent() != Some(inventory[index].0.as_path()) {
                continue;
            }
            candidates.push(Candidate {
                area: index,
                listed,
            });
        }
    }
    candidates.sort_by(|left, right| {
        left.listed
            .path
            .cmp(&right.listed.path)
            .then(left.listed.id.cmp(&right.listed.id))
    });

    let start = pass.resume_after.as_ref().map_or(0, |after| {
        candidates.partition_point(|candidate| RootKey::of(&candidate.listed) <= *after)
    });
    let mut roots = Vec::new();
    let mut examined = 0;
    let mut last = None;
    for offset in 0..candidates.len() {
        if pass.spent()
            || pass.root_limit.is_some_and(|limit| examined >= limit)
            || pass.plan_limit.is_some_and(|limit| roots.len() >= limit)
        {
            break;
        }
        let candidate = &candidates[(start + offset) % candidates.len()];
        let (_, area) = &inventory[candidate.area];
        let listed = &candidate.listed;
        examined += 1;
        last = Some(RootKey::of(listed));
        let rows = by_root
            .get(listed.path.as_path())
            .map_or(&[][..], Vec::as_slice);
        let root = barge::Root {
            id: listed.id.clone(),
            path: listed.path.clone(),
            label: listed.label.clone(),
            folder: String::new(),
            created_unix_ms: listed.created_unix_ms,
            expires_unix_ms: listed.expires_unix_ms,
        };
        let ownership = owner(&root.path, &root.id, rows);
        let historical = ownership.is_none()
            && fs::symlink_metadata(root.path.join(outputs::MARKER))
                .is_err_and(|error| error.kind() == ErrorKind::NotFound)
            && !listed.pinned
            && rows
                .iter()
                .all(|row| !row.live() && row.barge_id.as_ref().is_none_or(|id| id == &root.id))
            && rows.iter().any(|row| {
                row.barge_id.as_ref() == Some(&root.id)
                    && row.pruned_ms.is_none()
                    && released_checkout_known(row, &lookups)
            });
        let proof = match ownership {
            Some(owner) if owner.matches_area(control, &root.path, area, &lookups) => {
                reason(control, &owner, &root, policy, &lookups).map(|reason| Proof {
                    reason,
                    marker_sha256: owner.digest,
                    root_dev: owner.dev,
                    root_ino: owner.ino,
                })
            }
            _ => None,
        };
        if proof.is_some() || historical {
            roots.push(PlannedRoot {
                area: area.key().label(),
                id: root.id,
                path: root.path,
                expiry: proof,
            });
        }
    }
    roots.sort_by(|left, right| left.path.cmp(&right.path).then(left.id.cmp(&right.id)));
    roots.dedup();
    Preview {
        version: super::PLAN_VERSION.to_owned(),
        registry_revision: registry.revision,
        coverage: Coverage {
            examined,
            deferred: candidates.len() - examined,
            inventory_truncated: !inventory_complete,
        },
        resume_after: last.or_else(|| pass.resume_after.clone()),
        roots,
    }
}

/// Recheck the plan under the checkout binding mutex. Keep the mutex through
/// Barge's eviction so a new command cannot validate a link while it moves.
pub(super) fn evict(
    internal: &Store,
    registry: &Registry,
    planned: &PlannedRoot,
    proof: &Proof,
    policy: Policy,
) -> Result<Disposition, String> {
    let control = internal.owner_control();
    oxide_storage::lease::check_control_writer(control).map_err(|error| error.to_string())?;
    let rows: Vec<_> = registry
        .rows
        .iter()
        .filter(|row| row.root == planned.path)
        .collect();
    let before = owner(&planned.path, &planned.id, &rows).ok_or("the output owner changed")?;
    let checkout = &before.marker.checkout;
    let _use_gate = internal
        .try_lock_output_expiry(checkout)?
        .ok_or("the checkout is preparing or using outputs")?;
    let _binding = internal
        .try_lock_binding(checkout)?
        .ok_or("the checkout is binding outputs")?;
    if !internal.output_expiry_is_quiet(checkout)? {
        return Err("the checkout has active or uncertain writers".to_owned());
    }
    let owner = owner(&planned.path, &planned.id, &rows).ok_or("the output owner changed")?;
    if owner.digest != proof.marker_sha256
        || (owner.dev, owner.ino) != (proof.root_dev, proof.root_ino)
        || owner.marker.checkout != *checkout
    {
        return Err("the output marker changed".to_owned());
    }
    let selected = Selected {
        kind: owner.marker.kind(),
        root: planned.path.clone(),
        volume_uuid: owner.marker.volume_uuid().map(str::to_owned),
        nonce: owner.marker.nonce().map(str::to_owned),
        generation: owner.marker.generation(),
    };
    let lookups = Lookups::new(control);
    let (account, config) = output_area_config(control, &selected, lookups.registered()?)?;
    let area = Storage::open(&account)?
        .existing_area(&config)?
        .ok_or("the output area disappeared")?;
    let root = area
        .resolve(&planned.id)
        .map_err(|error| error.to_string())?;
    if root.path != planned.path
        || area.key().label() != planned.area
        || reason(control, &owner, &root, policy, &lookups) != Some(proof.reason)
    {
        return Err("the output identity or expiry changed".to_owned());
    }
    let receipt = match owner.receipt(control) {
        Ok(receipt) => receipt,
        Err(_) if proof.reason == Reason::CheckoutGone => None,
        Err(error) => return Err(error),
    };
    if let Some(receipt) = receipt.filter(Receipt::holds_selection) {
        record_recovery(control, &receipt, &root.path)?;
    }
    retired::remember(control, &root.path, Some(&root.id))?;
    let pinned = pin_record_exists(&root.path, &root.id)?;
    if pinned {
        area.unpin(&root.id).map_err(|error| error.to_string())?;
    }
    let result = evict_barge(&area, &root.id);
    if pinned && result.is_err() {
        area.pin(&root.id, "selected by an Oxide output receipt")
            .map_err(|error| {
                format!("eviction was refused and the output pin could not be restored: {error}")
            })?;
    }
    result
}

fn recovery_name(id: &str) -> String {
    format!(".expired-{id}.json")
}

pub(crate) fn read_recovery(control: &Path, id: &str) -> Result<Vec<Selected>, String> {
    let path = registry_dir(control).join(recovery_name(id));
    let Some(file) = store::private_file(&path, false)? else {
        return Ok(Vec::new());
    };
    let mut bytes = Vec::new();
    file.take(RECOVERY_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    if bytes.len() as u64 > RECOVERY_BYTES {
        return Err("the output expiry record exceeds its byte limit".to_owned());
    }
    let recorded: Vec<Selected> =
        serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
    if recorded.len() > RECOVERY_ROOTS {
        return Err("the output expiry record exceeds its root limit".to_owned());
    }
    Ok(recorded)
}

pub(crate) fn keep_recovery(
    control: &Path,
    receipt: &Receipt,
    recorded: &[Selected],
) -> Result<(), String> {
    let directory = registry_dir(control);
    let name = recovery_name(receipt.checkout_id());
    let retained: Vec<_> = recorded
        .iter()
        .filter(|selected| {
            receipt.holds_selection()
                && receipt
                    .links()
                    .iter()
                    .any(|placement| placement.selected_ref() == Some(*selected))
        })
        .collect();
    if retained.is_empty() {
        return match fs::remove_file(directory.join(name)) {
            Ok(()) => sync_directory(&directory),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.to_string()),
        };
    }
    let bytes = serde_json::to_vec(&retained).map_err(|error| error.to_string())?;
    if bytes.len() as u64 > RECOVERY_BYTES || retained.len() > RECOVERY_ROOTS {
        return Err("the output expiry record exceeds its bounds".to_owned());
    }
    store::atomic_write_private(&directory, &name, &bytes).map_err(|error| error.to_string())
}

fn record_recovery(control: &Path, receipt: &Receipt, path: &Path) -> Result<(), String> {
    let mut retired = read_recovery(control, receipt.checkout_id())?;
    for selected in receipt
        .links()
        .iter()
        .filter_map(|placement| placement.selected_ref())
    {
        if selected.root() == path && !retired.contains(selected) {
            retired.push(selected.clone());
        }
    }
    if retired.is_empty() {
        Ok(())
    } else {
        keep_recovery(control, receipt, &retired)
    }
}

pub(super) fn absent_rows(registry: &Registry, deadline: Instant) -> HashSet<PathBuf> {
    let mut absent = HashSet::new();
    for row in &registry.rows {
        if Instant::now() >= deadline {
            break;
        }
        if row.pruned_ms.is_some() {
            continue;
        }
        if !fs::symlink_metadata(&row.root).is_err_and(|error| error.kind() == ErrorKind::NotFound)
        {
            continue;
        }
        let positive = if row.pending || row.reservation.is_some() || row.cancelling.is_some() {
            checkout_state(&row.checkout, row.checkout_volume_uuid.as_deref()) == Checkout::Gone
        } else if row.root_kind == RootKind::External {
            row.root
                .parent()
                .and_then(checkout_volume_uuid)
                .zip(row.volume_uuid.as_ref())
                .is_some_and(|(actual, expected)| actual.eq_ignore_ascii_case(expected))
        } else {
            row.root.parent().is_some_and(outputs::is_real_dir_path)
                || checkout_state(&row.checkout, row.checkout_volume_uuid.as_deref())
                    == Checkout::Gone
        };
        if positive {
            absent.insert(row.root.clone());
        }
    }
    absent
}

fn due(metadata: &fs::Metadata) -> bool {
    metadata
        .modified()
        .ok()
        .and_then(|modified| modified.elapsed().ok())
        .is_some_and(|age| age >= AUTO_INTERVAL)
}

/// The resume point a bounded pass publishes for the next one. A missing or
/// unreadable cursor simply starts the pass at the first candidate: every pass
/// is a snapshot and re-verifies each root it plans.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CursorDoc {
    version: String,
    after: RootKey,
}

fn read_cursor(control: &Path) -> Option<RootKey> {
    let path = registry_dir(control).join(CURSOR_FILE);
    let file = store::private_file(&path, false).ok().flatten()?;
    let mut bytes = Vec::new();
    file.take(CURSOR_BYTES + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > CURSOR_BYTES {
        return None;
    }
    let doc: CursorDoc = serde_json::from_slice(&bytes).ok()?;
    (doc.version == CURSOR_VERSION).then_some(doc.after)
}

fn write_cursor(control: &Path, after: &RootKey) -> Result<(), String> {
    let doc = CursorDoc {
        version: CURSOR_VERSION.to_owned(),
        after: after.clone(),
    };
    let bytes = serde_json::to_vec(&doc).map_err(|error| error.to_string())?;
    store::atomic_write_private(&registry_dir(control), CURSOR_FILE, &bytes)
        .map_err(|error| format!("cannot publish the output expiry cursor: {error}"))
}

/// The leased invocation hands off maintenance after releasing its own use
/// guard, even if it found a registry too full to make a reservation.
pub(crate) struct ExpiryHandoff(pub(crate) PathBuf);

impl Drop for ExpiryHandoff {
    fn drop(&mut self) {
        if std::env::var_os(crate::handoff::INTERNAL_MARKER).is_none()
            && process::received_signal().is_none()
            && crate::budget::origin().is_none()
            && !store::writer_updated()
        {
            schedule(&self.0);
        }
    }
}

fn schedule(control: &Path) {
    let directory = registry_dir(control);
    if !directory.join(REGISTRY_FILE).is_file() {
        return;
    }
    match fs::symlink_metadata(directory.join(STAMP)) {
        Ok(meta) if meta.is_file() && due(&meta) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        _ => return,
    }
    let _ = crate::runner::spawn_detached_worker(WORKER, control);
}

fn claim_attempt(directory: &Path) -> Result<Option<File>, String> {
    let path = directory.join(STAMP);
    let Some(file) = store::private_file(&path, true)? else {
        return Ok(None);
    };
    if !store::flock_nonblocking(&file)? {
        return Ok(None);
    }
    let metadata = file.metadata().map_err(|error| error.to_string())?;
    if metadata.len() != 0 && !due(&metadata) {
        return Ok(None);
    }
    // Publish the time while holding the same inode's lock. A crash leaves
    // an hourly retry, and concurrent launches cannot both take an attempt.
    (&file).write_all(b"1").map_err(|error| error.to_string())?;
    Ok(Some(file))
}

pub(crate) fn hidden() -> Option<u8> {
    let mut args = std::env::args_os().skip(1);
    if args.next()? != WORKER {
        return None;
    }
    let Some(requested) = args.next().map(PathBuf::from) else {
        return Some(2);
    };
    if args.next().is_some() || !requested.is_absolute() {
        return Some(2);
    }
    Some(u8::from(auto_sweep(&requested).is_err()))
}

fn settle_trash(control: &Path, pass: &Pass<'_>) {
    for (parent, area) in areas(control, pass) {
        if pass.spent() {
            break;
        }
        let trash = parent.join(".trash");
        if !fs::symlink_metadata(&trash).is_ok_and(|meta| meta.is_dir())
            || !fs::read_dir(trash).is_ok_and(|mut entries| entries.next().is_some())
        {
            continue;
        }
        let account = output_account(control, &parent);
        if let Ok(mut writable) = Storage::open(&account).and_then(|storage| storage.areas()) {
            if let Some(current) = writable.pop().filter(|current| {
                writable.is_empty()
                    && current.record() == area.record()
                    && current.volume().spec() == area.volume().spec()
            }) {
                let _ = current.sweep_trash();
            }
        }
    }
}

fn auto_sweep(requested: &Path) -> Result<(), String> {
    let settings = store::settings()?;
    let Some(internal) = Store::open_recorded(&settings)? else {
        return Ok(());
    };
    let control = internal.owner_control();
    if control != requested {
        return Err("the output expiry control directory changed".to_owned());
    }
    let directory = registry_dir(control);
    let registry = require_ready(&internal, control)?;
    let Some(_attempt) = claim_attempt(&directory)? else {
        return Ok(());
    };
    let policy = Policy::current(settings.output_ttl_days);
    let mut pass = Pass::until(Instant::now() + AUTO_PREVIEW_TIME);
    pass.plan_limit = Some(AUTO_BATCH);
    pass.resume_after = read_cursor(control);
    let planned = preview(control, &registry, policy, &pass);
    let deadline = Instant::now() + AUTO_TIME;
    apply_plan(&internal, &registry, &planned, policy, deadline, false)?;
    settle_trash(control, &Pass::until(deadline));
    // Advance only after the plan settled, so a failed pass retries the same
    // window. The next pass resumes past every root this one examined, which is
    // what makes successive passes reach the rest of the store.
    if let Some(after) = planned.resume_after.as_ref() {
        write_cursor(control, after)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
