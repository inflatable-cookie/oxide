//! Oxide's retention policy for roots already owned by Barge.

use super::{
    apply_plan, checkout_volume_uuid, evict_barge, hex64, note_gap, output_account,
    output_area_config, output_roots, pin_record_exists, registry_dir, require_ready, retired,
    sync_directory, Applied, AreaKey, Coverage, Disposition, InventoryGap, Observed, PlannedRoot,
    Preview, Registered, Registry, Resume, RootKey, Row, REGISTRY_FILE,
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
/// The automatic pass's listing window. It has its own budget, so a slow listing
/// can never consume the time set aside for examining roots.
const AUTO_LIST_TIME: Duration = Duration::from_secs(10);
/// The automatic pass's examination window, after its listing window.
const AUTO_EXAMINE_TIME: Duration = Duration::from_secs(10);
const AUTO_INTERVAL: Duration = Duration::from_hours(1);
const WORKER: &str = "__oxide-expire-outputs";
const STAMP: &str = ".expiry-attempt.lock";
// Dot-prefixed like the attempt stamp and recovery records: the registry seed
// reads every other `*.json` in this directory as a receipt stub.
const CURSOR_FILE: &str = ".prune-cursor.json";
const CURSOR_VERSION: &str = "oxide.outputs.prune-cursor/2";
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
    /// The device this preview observed. Eviction compares it exactly: a device
    /// is only a mount-session fact, so a plan taken before a remount is refused
    /// and must be previewed again.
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

/// Every declared output area, in the stable order a pass walks them. Enumerating
/// the accounts finds marker-owned roots even when the registry stopped growing.
///
/// The second value is the reason the enumeration fell short, so the pass cannot
/// claim it saw every area. An area whose parent cannot be canonicalised — an
/// absent volume — is left out without a gap: its roots are not reachable at all,
/// so there is no work to defer.
fn output_areas(
    control: &Path,
    deadline: Instant,
    now: &dyn Fn() -> Instant,
) -> (Vec<(PathBuf, barge::Area)>, Option<InventoryGap>) {
    let mut areas = Vec::new();
    let mut gap = None;
    let entries = match fs::read_dir(control.join("output-storage")) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return (areas, gap),
        Err(_) => return (areas, Some(InventoryGap::Unreadable)),
    };
    for (seen, entry) in entries.enumerate() {
        if seen >= MAX_ACCOUNTS {
            gap = Some(note_gap(gap, InventoryGap::AccountCap));
            break;
        }
        if now() >= deadline {
            gap = Some(note_gap(gap, InventoryGap::Window));
            break;
        }
        let Ok(entry) = entry else {
            gap = Some(note_gap(gap, InventoryGap::Unreadable));
            continue;
        };
        if !entry.file_name().to_str().is_some_and(hex64)
            || !entry.file_type().is_ok_and(|kind| kind.is_dir())
        {
            continue;
        }
        let account = entry.path();
        let Ok(declared) = Storage::open_read_only(&account).and_then(|storage| storage.areas())
        else {
            gap = Some(note_gap(gap, InventoryGap::Unreadable));
            continue;
        };
        areas.extend(declared.into_iter().filter_map(|area| {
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
        }));
    }
    areas.sort_by(|left, right| {
        AreaKey::new(&left.0, &left.1).cmp(&AreaKey::new(&right.0, &right.1))
    });
    (areas, gap)
}

struct Owner {
    marker: outputs::Marker,
    checkout_uuid: Option<String>,
    digest: String,
    dev: u64,
    ino: u64,
    /// A row recorded an earlier mount session's device, and the root's
    /// identity was re-established by volume UUID and inode.
    remounted: bool,
}

fn owner(path: &Path, id: &str, rows: &[&Row]) -> Option<Owner> {
    let observed = Observed::of(path)?;
    // One read supplies both the parsed marker and the digest the plan carries.
    let read = outputs::read_prune_marker(path).ok()?;
    let marker = read.marker;
    if !outputs::safe_absolute(&marker.checkout)
        || crate::identity::digest(&marker.checkout.to_string_lossy()) != marker.checkout_id
    {
        return None;
    }
    let mut checkout_uuid = marker.checkout_volume_uuid.clone();
    let mut remounted = false;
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
            || !observed.names(row)
            || row
                .marker_digest
                .as_ref()
                .is_some_and(|recorded| recorded != &read.digest)
        {
            return None;
        }
        remounted |= row.root_dev.is_some_and(|dev| dev != observed.dev);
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
        dev: observed.dev,
        ino: observed.ino,
        remounted,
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

/// One preview pass: where it resumes, how long it may list and examine, and how
/// many roots it may plan. Production measures the wall clock; tests supply a
/// clock they control, so a pass cut short by a deadline is reproducible.
///
/// Listing and examination have separate windows. Area listing is per-root work
/// on the storage volume, and sharing one window let it consume all of it: the
/// pass then examined nothing and the next pass repeated the same listing. The
/// examination window starts when listing ends, so it is always available.
pub(super) struct Pass<'a> {
    /// Stop enumerating accounts and area records at this instant. It is the
    /// pass's whole allowance: this step is cheap, so it must not share the
    /// listing window and inherit its stall.
    inventory_deadline: Instant,
    /// Stop listing further areas at this instant. A pass always lists at least
    /// one area, so its listing position still moves when listing is this slow.
    listing_deadline: Instant,
    /// How long to examine candidates once listing has finished.
    examine_window: Duration,
    /// Stop examining after this many candidates. `None` examines every one.
    root_limit: Option<usize>,
    /// Stop once this many roots are planned, which bounds the evictions a pass
    /// may start. `None` plans every eligible root it examines.
    plan_limit: Option<usize>,
    /// Continue from where a bounded pass stopped.
    resume: Resume,
    /// A test clock; production uses [`Instant::now`].
    clock: Option<&'a dyn Fn() -> Instant>,
}

impl Pass<'_> {
    /// A pass bounded only by its safety deadline: the explicit preview, which
    /// lists and examines everything so an operator always sees every candidate.
    pub(super) fn until(deadline: Instant) -> Self {
        Self {
            inventory_deadline: deadline,
            listing_deadline: deadline,
            examine_window: deadline.saturating_duration_since(Instant::now()),
            root_limit: None,
            plan_limit: None,
            resume: Resume::default(),
            clock: None,
        }
    }

    /// The automatic pass: a bounded listing window, then a bounded examination
    /// window with its own time, so slow listing cannot starve examination.
    fn automatic(start: Instant) -> Self {
        Self {
            inventory_deadline: start + AUTO_LIST_TIME + AUTO_EXAMINE_TIME,
            listing_deadline: start + AUTO_LIST_TIME,
            examine_window: AUTO_EXAMINE_TIME,
            root_limit: None,
            plan_limit: Some(AUTO_BATCH),
            resume: Resume::default(),
            clock: None,
        }
    }

    fn now(&self) -> Instant {
        self.clock.map_or_else(Instant::now, |clock| clock())
    }

    fn listing_spent(&self) -> bool {
        self.now() >= self.listing_deadline
    }

    /// The instant examination stops. Evaluated once listing finishes, so a
    /// listing that overran its window cannot consume the examination time.
    fn examining_until(&self) -> Instant {
        self.now() + self.examine_window
    }
}

/// A listed root that needs examination, and which area listed it.
struct Candidate {
    area: usize,
    listed: barge::RootInfo,
}

/// Preview the roots this pass may expire. The pass lists a window of output
/// areas, then examines candidates from its resume point in a stable
/// `(path, id)` order, wrapping once.
///
/// The window advances only after every candidate it found was examined, so a
/// root can never be skipped: while anything is deferred the same window is
/// listed again and the root cursor continues through it. Listing always takes
/// at least one area, so a pass whose listing window is spent still moves on.
pub(super) fn preview(
    control: &Path,
    registry: &Registry,
    policy: Policy,
    pass: &Pass<'_>,
) -> Preview {
    let by_root = rows_by_root(registry);
    let lookups = Lookups::new(control);
    // Enumerating accounts and area records is cheap next to listing a window,
    // so it gets the pass's whole allowance instead of being cut short by the
    // listing window. A shortfall here is still reported.
    let (areas, enumeration) = output_areas(control, pass.inventory_deadline, &|| pass.now());
    let mut candidates = Vec::new();
    let mut inventory = enumeration;
    let mut listed = pass.resume.area.clone();
    let first_area = pass.resume.area.as_ref().map_or(0, |after| {
        areas.partition_point(|area| AreaKey::new(&area.0, &area.1) <= *after)
    });
    let mut listing = false;
    'listing: for offset in 0..areas.len() {
        if listing && pass.listing_spent() {
            inventory = Some(note_gap(inventory, InventoryGap::Window));
            break;
        }
        let index = (first_area + offset) % areas.len();
        let (parent, area) = &areas[index];
        listing = true;
        listed = Some(AreaKey::new(parent, area));
        let Ok(roots) = output_roots(area) else {
            // The area exists but could not be listed. The window still moves on:
            // a permanently unreadable area must not stall every later one, and
            // the walk retries it on its next cycle.
            inventory = Some(note_gap(inventory, InventoryGap::Unreadable));
            continue;
        };
        for listed_root in roots {
            if candidates.len() >= MAX_ROOTS {
                inventory = Some(note_gap(inventory, InventoryGap::Window));
                break 'listing;
            }
            if listed_root.held || listed_root.path.parent() != Some(parent.as_path()) {
                continue;
            }
            candidates.push(Candidate {
                area: index,
                listed: listed_root,
            });
        }
    }
    candidates.sort_by(|left, right| {
        left.listed
            .path
            .cmp(&right.listed.path)
            .then(left.listed.id.cmp(&right.listed.id))
    });

    let first_root = pass.resume.root.as_ref().map_or(0, |after| {
        candidates.partition_point(|candidate| RootKey::of(&candidate.listed) <= *after)
    });
    let examine_until = pass.examining_until();
    let mut roots = Vec::new();
    let mut remounted = Vec::new();
    let mut examined = 0;
    let mut last = None;
    for offset in 0..candidates.len() {
        if pass.now() >= examine_until
            || pass.root_limit.is_some_and(|limit| examined >= limit)
            || pass.plan_limit.is_some_and(|limit| roots.len() >= limit)
        {
            break;
        }
        let candidate = &candidates[(first_root + offset) % candidates.len()];
        let (_, area) = &areas[candidate.area];
        let listed_root = &candidate.listed;
        examined += 1;
        last = Some(RootKey::of(listed_root));
        let rows = by_root
            .get(listed_root.path.as_path())
            .map_or(&[][..], Vec::as_slice);
        let root = barge::Root {
            id: listed_root.id.clone(),
            path: listed_root.path.clone(),
            label: listed_root.label.clone(),
            folder: String::new(),
            created_unix_ms: listed_root.created_unix_ms,
            expires_unix_ms: listed_root.expires_unix_ms,
        };
        let ownership = owner(&root.path, &root.id, rows);
        if ownership.as_ref().is_some_and(|owner| owner.remounted) {
            remounted.push(root.path.clone());
        }
        let historical = ownership.is_none()
            && fs::symlink_metadata(root.path.join(outputs::MARKER))
                .is_err_and(|error| error.kind() == ErrorKind::NotFound)
            && !listed_root.pinned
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
    let deferred = candidates.len() - examined;
    roots.sort_by(|left, right| left.path.cmp(&right.path).then(left.id.cmp(&right.id)));
    roots.dedup();
    remounted.sort();
    remounted.dedup();
    Preview {
        version: super::PLAN_VERSION.to_owned(),
        registry_revision: registry.revision,
        coverage: Coverage {
            examined,
            deferred,
            inventory,
        },
        resume: Resume {
            // Advance the listing window only when everything it offered was
            // examined; otherwise the next pass continues inside this window.
            area: if deferred == 0 {
                listed
            } else {
                pass.resume.area.clone()
            },
            root: last.or_else(|| pass.resume.root.clone()),
        },
        roots,
        remounted,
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
    resume: Resume,
}

fn read_cursor(control: &Path) -> Option<Resume> {
    let path = registry_dir(control).join(CURSOR_FILE);
    let file = store::private_file(&path, false).ok().flatten()?;
    let mut bytes = Vec::new();
    file.take(CURSOR_BYTES + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > CURSOR_BYTES {
        return None;
    }
    let doc: CursorDoc = serde_json::from_slice(&bytes).ok()?;
    (doc.version == CURSOR_VERSION).then_some(doc.resume)
}

fn write_cursor(control: &Path, resume: &Resume) -> Result<(), String> {
    let doc = CursorDoc {
        version: CURSOR_VERSION.to_owned(),
        resume: resume.clone(),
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

fn settle_trash(control: &Path, deadline: Instant) {
    let now = Instant::now;
    let (areas, _) = output_areas(control, deadline, &now);
    for (parent, area) in areas {
        if Instant::now() >= deadline {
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
    let started = Instant::now();
    let mut pass = Pass::automatic(started);
    pass.resume = read_cursor(control).unwrap_or_default();
    let planned = preview(control, &registry, policy, &pass);
    // The application gets its own window after the preview, so a slow preview
    // can never leave it with no time to free what it found.
    let deadline = Instant::now() + AUTO_TIME;
    let applied = apply_plan(&internal, &registry, &planned, policy, deadline, false)?;
    settle_trash(control, deadline);
    write_cursor(control, &next_resume(&planned, &applied, &pass.resume))?;
    Ok(())
}

/// The cursor a pass publishes. When the apply deadline cut the plan short, the
/// roots nobody attempted must be offered again before the walk moves on, so the
/// listing window is held back and the next pass resumes after the last planned
/// root that was attempted.
///
/// A cut before the first attempt — `absent_rows` can spend the whole apply
/// window — has no attempted root to resume after, so the pass restarts where it
/// began. Falling back to the last root the preview examined would skip every
/// eligible root in between. Roots Barge refused are not a reason to hold back.
fn next_resume(planned: &Preview, applied: &Applied, previous: &Resume) -> Resume {
    if applied.cut {
        Resume {
            area: previous.area.clone(),
            root: applied.last.clone().or_else(|| previous.root.clone()),
        }
    } else {
        planned.resume.clone()
    }
}

#[cfg(test)]
mod tests;
