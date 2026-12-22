//! Output selection workflow records and Barge area pruning.
//!
//! Receipts and their bounded index describe Oxide member links and pending
//! transitions. Barge alone decides storage ownership, holds, pins and trash.
//! Historical registries with non-empty prune intents are refused safely.

mod expiry;
mod retired;

pub(crate) use expiry::{hidden as hidden_expiry, keep_recovery, read_recovery, ExpiryHandoff};

use crate::outputs::{self, Receipt, RootKind, Selected};
use crate::process;
use crate::store::{self, Store};
use oxide_storage::disk_sync;
use oxide_storage::storage::{AreaConfig, Storage};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::cell::OnceCell;
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

pub const REGISTRY_VERSION: &str = "oxide.outputs.registry/2";
/// Schema 1 named only a whole `target` placement; schema 2 names one
/// reference per profile member and is read from a version-1 document without
/// changing its meaning.
const LEGACY_REGISTRY_VERSION: &str = "oxide.outputs.registry/1";
const REGISTRY_FILE: &str = "registry.json";
const REGISTRY_SCHEMA: u32 = 2;
const LEGACY_REGISTRY_SCHEMA: u32 = 1;
const OBSERVATIONS_FILE: &str = "prune-observations.json";
const MAX_REGISTRY_BYTES: u64 = 4 * 1024 * 1024;
const MAX_PLAN_BYTES: u64 = 32 * 1024 * 1024;
/// The plan document these commands write and read.
const PLAN_VERSION: &str = "oxide.outputs.barge-prune/4";
/// An explicit preview examines every candidate, so this bound only stops a
/// pathologically stuck volume from wedging the command.
const EXPLICIT_PRUNE_TIME: Duration = Duration::from_hours(24);
/// The part of an application's window the absent-root scan may use. It settles
/// rows for roots that vanished outside Oxide, and a slow scan must not consume
/// the time set aside for evicting the roots the plan names.
const ABSENT_SCAN_TIME: Duration = Duration::from_secs(10);
const MAX_ROWS: usize = 4096;
const ROW_LIMIT: &str = "the registry row limit was reached";
const MAX_TEXT_BYTES: usize = 1024;
pub(crate) const SNAPSHOT_MAX_BYTES: u64 = 64 * 1024 * 1024;
const SNAPSHOT_TIME: Duration = Duration::from_secs(10);

/// The registry's one writer-facing document.
#[derive(Clone, Debug, Serialize)]
struct Registry {
    version: String,
    /// The frozen numeric registry format (`REGISTRY_SCHEMA`); `version`
    /// names the same format in text.
    #[serde(default)]
    schema: u32,
    /// Advanced before every changed receipt, selection or root effect.
    revision: u64,
    complete: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    incomplete: Option<Incomplete>,
    /// The initialization transaction that created this registry.
    created_by: String,
    #[serde(default)]
    rows: Vec<Row>,
    /// Historical prune journals; refused safely if non-empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    intents: Vec<serde_json::Value>,
}

impl<'de> Deserialize<'de> for Registry {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct RegistryDoc {
            version: String,
            #[serde(default)]
            schema: u32,
            revision: u64,
            complete: bool,
            #[serde(default)]
            incomplete: Option<Incomplete>,
            created_by: String,
            #[serde(default)]
            rows: Vec<Row>,
            #[serde(default)]
            intents: Vec<serde_json::Value>,
            /// Tolerated when empty for compatibility with existing registries;
            /// refused if non-empty.
            #[serde(default)]
            cancelled_overflow: Vec<serde_json::Value>,
        }
        let doc = RegistryDoc::deserialize(deserializer)?;
        if !doc.cancelled_overflow.is_empty() {
            return Err(serde::de::Error::custom(
                "the output registry contains unfinished overflow cancellations; recover or remove them before continuing",
            ));
        }
        Ok(Registry {
            version: doc.version,
            schema: doc.schema,
            revision: doc.revision,
            complete: doc.complete,
            incomplete: doc.incomplete,
            created_by: doc.created_by,
            rows: doc.rows,
            intents: doc.intents,
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Incomplete {
    reason: String,
    since_ms: u64,
    transaction: String,
}

/// One live reference to an output root. Rows key by checkout, placement
/// member and root; history rows keep `selected`/`pending` false and never
/// grant deletion authority.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Row {
    checkout_id: String,
    checkout: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    checkout_volume_uuid: Option<String>,
    receipt: PathBuf,
    member: String,
    root: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    barge_id: Option<String>,
    root_kind: RootKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    volume_uuid: Option<String>,
    recipe: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    nonce: Option<String>,
    /// The root's own immutable creation generation, read from its owner
    /// marker when the row is written (oxide#218). Rows written before
    /// oxide#152 recorded the receipt's committed selection generation
    /// instead; `judge_recorded_root` reconciles exactly that superseded shape
    /// from the recorded marker digest, and never a changed marker.
    generation: u64,
    /// The root's device and inode when the selection was committed. A device
    /// names one mount session, so a root on a remounted volume is matched by
    /// its volume UUID and inode instead (see `names_same_root`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    root_dev: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    root_ino: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    marker_digest: Option<String>,
    selected: bool,
    pending: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pruned_ms: Option<u64>,
    /// The receipt reservation transaction that created this pending row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reservation: Option<String>,
    /// Set durably before an unused reservation's receipt drops it; binding
    /// refuses the reservation from then on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cancelling: Option<String>,
}

impl Row {
    fn live(&self) -> bool {
        self.selected || self.pending || self.reservation.is_some() || self.cancelling.is_some()
    }

    /// The selected-root shape this row records, for the readers that need a
    /// [`Selected`] (a row is never a receipt: this grants no authority).
    fn to_selected(&self) -> Selected {
        Selected {
            kind: self.root_kind,
            root: self.root.clone(),
            volume_uuid: self.volume_uuid.clone(),
            nonce: self.nonce.clone(),
            generation: self.generation,
        }
    }
}

/// A fresh random 128-bit root or transaction nonce, lowercase hex. Entropy
/// failure refuses; no fallback value is ever derived from a path or clock.
#[allow(unsafe_code, reason = "Calls libc getentropy")]
pub fn fresh_nonce() -> Result<String, String> {
    let mut bytes = [0u8; 16];
    // SAFETY: the pointer is valid for the buffer's length and getentropy has
    // no other precondition.
    let status = unsafe { libc::getentropy(bytes.as_mut_ptr().cast(), bytes.len()) };
    if status != 0 {
        return Err(format!(
            "cannot read entropy for an output nonce: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(oxide_storage::lower_hex(&bytes))
}

fn registry_path(control: &Path) -> PathBuf {
    control.join("outputs").join(REGISTRY_FILE)
}

fn registry_dir(control: &Path) -> PathBuf {
    control.join("outputs")
}

/// Ensure the shared forward format and the registry exist exactly once.
/// Called under the caller's checkout barrier for `checkout` and before its
/// admission lock; initialization refuses unless every writer in both pools
/// is positively closed (that barrier excepted).
pub fn ensure_ready(internal: &Store, checkout: &Path) -> Result<(), String> {
    let control = internal.owner_control().to_path_buf();
    let transaction = match internal.outputs_initialization()? {
        Some(store::OutputsInit::Ready { transaction, .. }) => transaction,
        _ => fresh_nonce()?,
    };
    internal.initialize_outputs(&transaction, Some(checkout), &|transaction, may_create| {
        create_or_validate_registry(&control, transaction, may_create)
    })?;
    let registry = ready_registry(&control)?;
    registry.validate()?;
    Ok(())
}

/// Seed the new registry once from the bounded committed receipts already in
/// the control directory. Any unreadable, malformed or oversized receipt makes
/// the sticky-incomplete flag instead of guessing.
fn seed_registry(control: &Path, registry: &mut Registry) -> Result<(), String> {
    #[derive(Deserialize)]
    struct Stub {
        checkout: PathBuf,
        checkout_id: String,
    }
    let directory = registry_dir(control);
    let deadline = Instant::now() + SNAPSHOT_TIME;
    let mut budget = SNAPSHOT_MAX_BYTES;
    let entries = match fs::read_dir(&directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(format!("cannot read {}: {error}", directory.display())),
    };
    for entry in entries {
        if Instant::now() > deadline || budget == 0 {
            return Err("the receipt seed exceeded its bounds".to_owned());
        }
        let entry = entry.map_err(|error| error.to_string())?;
        let name = entry.file_name();
        let name_text = name.to_string_lossy();
        if name_text.starts_with('.')
            || name_text == REGISTRY_FILE
            || name_text == OBSERVATIONS_FILE
            || !name_text.ends_with(".json")
        {
            continue;
        }
        // Only a real regular file is a receipt candidate: an entry type is
        // read without following a link.
        if !entry
            .file_type()
            .map_err(|error| error.to_string())?
            .is_file()
        {
            continue;
        }
        // Read through the same no-follow, owner-only open every receipt
        // reader uses, capped one byte past this seed's remaining budget so a
        // file that grew after its metadata is refused, not read whole.
        let Some(file) = store::private_file(&entry.path(), false)? else {
            continue;
        };
        let metadata = file.metadata().map_err(|error| error.to_string())?;
        if metadata.len() > budget {
            return Err("the receipt seed exceeded its byte budget".to_owned());
        }
        let mut bytes = Vec::new();
        file.take(budget.saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(|error| format!("cannot read {}: {error}", entry.path().display()))?;
        if bytes.len() as u64 > budget {
            return Err("the receipt seed exceeded its byte budget".to_owned());
        }
        budget = budget.saturating_sub(bytes.len() as u64);
        let stub: Stub = serde_json::from_slice(&bytes)
            .map_err(|error| format!("{} is invalid: {error}", entry.path().display()))?;
        let receipt =
            match outputs::read_receipt_for_prune(control, &stub.checkout, &stub.checkout_id) {
                Ok(Some(receipt)) => receipt,
                Ok(None) => continue,
                Err(error) => return Err(error),
            };
        let checkout_volume_uuid = checkout_volume_uuid(&stub.checkout);
        for placement in receipt.links() {
            let member = placement.member();
            for (selected, is_selected) in placement
                .selected_ref()
                .map(|selected| (selected, true))
                .into_iter()
                .chain(
                    placement
                        .prepared_ref()
                        .map(|prepared| (&prepared.to, false)),
                )
            {
                if registry.rows.iter().any(|row| {
                    row.checkout_id == stub.checkout_id
                        && row.member == member
                        && row.root == selected.root()
                }) {
                    continue;
                }
                if registry.rows.len() >= MAX_ROWS {
                    return Err("the receipt seed reached the registry row limit".to_owned());
                }
                let identity = root_identity(selected);
                registry.rows.push(Row {
                    checkout_id: stub.checkout_id.clone(),
                    checkout: stub.checkout.clone(),
                    checkout_volume_uuid: checkout_volume_uuid.clone(),
                    receipt: outputs::receipt_path_public(control, &stub.checkout_id),
                    member: member.to_owned(),
                    root: selected.root().to_path_buf(),
                    barge_id: None,
                    root_kind: selected.kind(),
                    volume_uuid: selected.volume_uuid().map(str::to_owned),
                    recipe: outputs::RECIPE_PUBLIC.to_owned(),
                    nonce: selected.nonce().map(str::to_owned),
                    generation: identity.generation(selected),
                    root_dev: identity.dev,
                    root_ino: identity.ino,
                    marker_digest: identity.digest,
                    selected: is_selected,
                    pending: !is_selected,
                    pruned_ms: None,
                    reservation: None,
                    cancelling: None,
                });
            }
        }
    }
    Ok(())
}

fn create_or_validate_registry(
    control: &Path,
    transaction: &str,
    may_create: bool,
) -> Result<(), String> {
    ensure_private_dir(&registry_dir(control))?;
    let path = registry_path(control);
    match fs::symlink_metadata(&path) {
        Ok(metadata) => {
            if !metadata.is_file() || metadata.file_type().is_symlink() {
                return Err(format!(
                    "{} is not a real registry file; refusing to initialize over it",
                    path.display()
                ));
            }
            let registry = read_registry(control)?
                .ok_or_else(|| format!("{} disappeared while initializing", path.display()))?;
            if registry.created_by != transaction {
                return Err(format!(
                    "{} was created by transaction {}, not the recorded {transaction}; refusing to resume an unknown initialization",
                    path.display(),
                    registry.created_by
                ));
            }
            registry.validate()
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if !may_create {
                // A fenced, ready pool whose registry disappeared is never
                // rebuilt: mutation refuses and prune keeps every root.
                return Err(format!(
                    "{} is missing but the control state records a ready registry; refusing to rebuild it",
                    path.display()
                ));
            }
            let mut registry = Registry {
                version: REGISTRY_VERSION.to_owned(),
                schema: REGISTRY_SCHEMA,
                revision: 1,
                complete: true,
                incomplete: None,
                created_by: transaction.to_owned(),
                rows: Vec::new(),
                intents: Vec::new(),
            };
            // Seed live references from the bounded committed receipts this
            // control directory already holds. Never from markers, and never
            // replacing an existing registry.
            if let Err(reason) = seed_registry(control, &mut registry) {
                registry.complete = false;
                registry.incomplete = Some(Incomplete {
                    reason: format!("the receipt seed was incomplete ({reason})"),
                    since_ms: process::now_ms(),
                    transaction: transaction.to_owned(),
                });
            }
            registry.validate()?;
            let bytes = serde_json::to_vec(&registry).map_err(|error| error.to_string())?;
            if bytes.len() as u64 > MAX_REGISTRY_BYTES {
                return Err("the output registry exceeds its byte limit".to_owned());
            }
            // Exclusive, no-follow creation: an existing registry is never
            // replaced or rebuilt.
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&path)
                .map_err(|error| format!("cannot create {}: {error}", path.display()))?;
            file.write_all(&bytes)
                .and_then(|()| disk_sync::file(&file, "output registry"))
                .map_err(|error| format!("cannot write {}: {error}", path.display()))?;
            sync_directory(&registry_dir(control))
        }
        Err(error) => Err(format!("cannot inspect {}: {error}", path.display())),
    }
}

/// Read the registry, refusing a missing, oversized, malformed or
/// foreign-version document. `Ok(None)` only when the file is positively
/// absent.
fn read_registry(control: &Path) -> Result<Option<Registry>, String> {
    let path = registry_path(control);
    let Some(file) = store::private_file(&path, false)? else {
        return Ok(None);
    };
    let mut bytes = Vec::new();
    file.take(MAX_REGISTRY_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    if bytes.len() as u64 > MAX_REGISTRY_BYTES {
        return Err(format!(
            "{} exceeds its {MAX_REGISTRY_BYTES}-byte limit",
            path.display()
        ));
    }
    let registry: Registry = serde_json::from_slice(&bytes)
        .map_err(|error| format!("{} is invalid: {error}", path.display()))?;
    registry.validate()?;
    Ok(Some(registry))
}

/// Require the forward format and registry to be ready without changing
/// anything: a dry run writes nothing, and a real run must not initialize
/// between preview and effect.
fn require_ready(store: &Store, control: &Path) -> Result<Registry, String> {
    let Some(store::OutputsInit::Ready { transaction, .. }) = store.outputs_initialization()?
    else {
        return Err(
            "the output registry is not initialized; run `oxide outputs adopt` once to establish the shared forward format, then prune"
                .to_owned(),
        );
    };
    let registry = ready_registry(control)?;
    if registry.created_by != transaction {
        return Err("the output registry does not match the recorded initialization".to_owned());
    }
    Ok(registry)
}

/// Refuse an output transition or replay before its first effect unless the
/// registry is ready (oxide#129). A pool adopted before the shared output
/// format has none; a command holding a slot cannot initialize it (its own
/// record is an open writer), so the refusal names the explicit upgrade.
pub fn require_registry(control: &Path) -> Result<(), String> {
    match read_registry(control)? {
        Some(_) => Ok(()),
        None => Err(registry_missing(control)),
    }
}

/// The refusal for a missing ready registry, shared by every reader so the
/// upgrade path is named identically.
fn registry_missing(control: &Path) -> String {
    format!(
        "outputs: the output registry {} is missing, so no owned-output receipt is written and the link, receipt and roots are unchanged. A pool from before the shared output format is upgraded by `oxide outputs adopt` (or `oxide outputs detach`) in this checkout once no other Oxide command runs in either pool",
        registry_path(control).display()
    )
}

/// The ready registry's current revision.
#[cfg(test)]
pub fn registry_revision(control: &Path) -> Result<u64, String> {
    Ok(ready_registry(control)?.revision)
}

/// The registry that must already be ready. Missing is never "empty".
fn ready_registry(control: &Path) -> Result<Registry, String> {
    read_registry(control)?.ok_or_else(|| {
        format!(
            "the output registry {} is missing; output mutation refuses and prune keeps every root",
            registry_path(control).display()
        )
    })
}

impl Registry {
    fn validate(&self) -> Result<(), String> {
        // `version` and `schema` name the same format; one without the other
        // is an unsupported document.
        let supported = matches!(
            (self.version.as_str(), self.schema),
            (REGISTRY_VERSION, REGISTRY_SCHEMA) | (LEGACY_REGISTRY_VERSION, LEGACY_REGISTRY_SCHEMA)
        );
        if !supported {
            return Err(format!(
                "the output registry has an unsupported version {:?}",
                self.version
            ));
        }
        if self.revision == 0 {
            return Err("the output registry has no revision".to_owned());
        }
        if !text(&self.created_by) {
            return Err("the output registry has an unusable transaction identity".to_owned());
        }
        if self.rows.len() > MAX_ROWS {
            return Err("the output registry exceeds a collection limit".to_owned());
        }
        if !self.intents.is_empty() {
            return Err(
                "the output registry contains historical prune intents; recover or remove them before continuing"
                    .to_owned(),
            );
        }
        if let Some(incomplete) = &self.incomplete {
            if self.complete || !text(&incomplete.reason) {
                return Err("the output registry has inconsistent incompleteness".to_owned());
            }
        }
        if !self.complete && self.incomplete.is_none() {
            return Err("the output registry is incomplete without a reason".to_owned());
        }
        for row in &self.rows {
            row.validate()?;
        }
        Ok(())
    }

    fn bump(&mut self) -> Result<(), String> {
        self.revision = self
            .revision
            .checked_add(1)
            .ok_or("the output registry revision is exhausted")?;
        Ok(())
    }
}

impl Row {
    fn validate(&self) -> Result<(), String> {
        if !hex64(&self.checkout_id)
            || !text(&self.member)
            || !text(&self.recipe)
            || !self.root.is_absolute()
            || !self.checkout.is_absolute()
            || !self.receipt.is_absolute()
        {
            return Err("the output registry has an unusable row".to_owned());
        }
        Ok(())
    }
}

fn sync_directory(path: &Path) -> Result<(), String> {
    File::open(path)
        .and_then(|file| disk_sync::directory(&file, "output registry directory"))
        .map_err(|error| format!("cannot sync {}: {error}", path.display()))
}

#[allow(unsafe_code, reason = "Calls libc getuid")]
fn ensure_private_dir(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(format!("cannot create {}: {error}", path.display())),
    }
    let metadata = fs::symlink_metadata(path)
        .map_err(|error| format!("cannot inspect {}: {error}", path.display()))?;
    // SAFETY: getuid has no preconditions.
    let uid = unsafe { libc::getuid() };
    if !metadata.is_dir()
        || metadata.file_type().is_symlink()
        || metadata.uid() != uid
        || metadata.mode() & 0o077 != 0
    {
        return Err(format!(
            "{} must be an owner-only directory",
            path.display()
        ));
    }
    Ok(())
}

fn text(value: &str) -> bool {
    !value.is_empty() && value.len() <= MAX_TEXT_BYTES && !value.contains('\0')
}

fn hex32(value: &str) -> bool {
    value.len() == 32
        && value
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

fn hex64(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    oxide_storage::lower_hex(&digest)
}

pub(crate) fn lock_registry(control: &Path) -> Result<File, String> {
    let path = registry_dir(control).join(".registry.lock");
    let file = store::private_file(&path, true)?.ok_or("the output registry lock is missing")?;
    crate::budget::lock(&file, "output registry")?;
    Ok(file)
}

/// Fence older writers, then take the registry lock: the one critical section
/// for a registry change and the receipt that goes with it. Admission is free
/// while their bytes reach disk.
pub(crate) fn lock_registry_for_publication(control: &Path) -> Result<File, String> {
    store::fence_output_writer(control)?;
    let registry = lock_registry(control)?;
    oxide_storage::lease::check_control_writer(control).map_err(|error| error.to_string())?;
    Ok(registry)
}

/// Publish one receipt's live references into the registry. Called from
/// `outputs::write_receipt` while the registry lock is held, and
/// strictly before the changed receipt becomes visible.
///
/// One row is kept per (checkout, member, root) reference. A legacy receipt's
/// one `target` placement keeps the schema-1 meaning exactly; a profile
/// receipt publishes one reference per positively identified member and
/// upgrades the document to schema 2, which only happens after the caller's
/// forward fence.
pub fn note_receipt(
    control: &Path,
    receipt: &Receipt,
    old_reservation: Option<&outputs::Reservation>,
) -> Result<(), String> {
    // One read and one validation: this is exactly the document whose
    // revision the receipt advances and whose rows it publishes into.
    let mut registry = read_registry(control)?.ok_or_else(|| registry_missing(control))?;
    if receipt.layout() == outputs::LayoutKind::Profile {
        REGISTRY_VERSION.clone_into(&mut registry.version);
        registry.schema = REGISTRY_SCHEMA;
    }
    let checkout_id = receipt.checkout_id().to_owned();
    let receipt_path = outputs::receipt_path_public(control, &checkout_id);
    let checkout_volume_uuid = checkout_volume_uuid(receipt.checkout());
    registry.bump()?;
    for placement in receipt.links() {
        note_placement(
            &mut registry,
            receipt,
            placement,
            &receipt_path,
            checkout_volume_uuid.as_deref(),
        )?;
    }
    // Members this receipt no longer places keep their identity as history but
    // are neither selected nor pending; a blocking prune intent still owns its
    // row.
    let members: Vec<String> = receipt
        .links()
        .iter()
        .map(|placement| placement.member().to_owned())
        .collect();
    for row in registry
        .rows
        .iter_mut()
        .filter(|row| row.checkout_id == checkout_id && !members.contains(&row.member))
    {
        row.selected = false;
        row.pending = false;
    }
    note_reservation(
        &mut registry,
        receipt,
        &receipt_path,
        checkout_volume_uuid,
        old_reservation,
    )?;
    pin_references(control, receipt, &registry)?;
    // A recorded ID is the generation's identity. Backfill missing IDs from
    // Barge's markers once per area, even when many rows share that area.
    let mut roots_by_area = HashMap::new();
    for row in &mut registry.rows {
        // Both checks are no-follow: a symlink is never a root directory and
        // never the marker inside one.
        if !row.live()
            || row.barge_id.is_some()
            || !crate::outputs::is_real_dir_path(&row.root)
            || fs::symlink_metadata(row.root.join(oxide_storage::storage::ROOT_MARKER)).is_err()
        {
            continue;
        }
        let selected = row.to_selected();
        let (account, config) = output_area_config(control, &selected, Registered::Fresh)?;
        let roots = match roots_by_area.entry((account, config.uuid.clone())) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                let area = Storage::open(&entry.key().0)?.declare(&config)?;
                entry.insert(
                    output_roots(&area)?
                        .into_iter()
                        .map(|root| (root.path, root.id))
                        .collect::<HashMap<_, _>>(),
                )
            }
        };
        row.barge_id = roots.get(&row.root).cloned();
    }
    write_registry(control, &registry)
}

/// Publish one placement's selected and proposed references.
fn note_placement(
    registry: &mut Registry,
    receipt: &Receipt,
    placement: &outputs::LinkPlacement,
    receipt_path: &Path,
    checkout_volume_uuid: Option<&str>,
) -> Result<(), String> {
    let checkout_id = receipt.checkout_id();
    let checkout = receipt.checkout();
    let member = placement.member();
    let selected = placement.selected_ref();
    let proposed = placement.prepared_ref().map(|prepared| &prepared.to);
    // A prepared transition still selects its committed root until the commit
    // is durable; a missing reference is never treated as non-selection.
    // Detach and pruned states retain identity but select nothing.
    let keep_selected = selected.is_some() && receipt.holds_selection();
    let mut matched_selected = false;
    let mut matched_pending = false;
    for row in registry
        .rows
        .iter_mut()
        .filter(|row| row.checkout_id == checkout_id && row.member == member)
    {
        if let Some(selected) = selected {
            if row.root == selected.root() {
                row.selected = keep_selected;
                matched_selected = keep_selected;
                row.pending = false;
                if keep_selected {
                    // The committed root now exists: refresh the identity the
                    // prune proof matches (a pending row had none yet). The row
                    // records the root's OWN immutable creation generation, not
                    // the selection's commit generation (oxide#218), and a
                    // placement that no longer describes the live marker leaves
                    // the recorded history exactly as it is.
                    let identity = root_identity(selected);
                    if identity.describes(selected) {
                        row.generation = identity.generation(selected);
                        row.root_dev = identity.dev;
                        row.root_ino = identity.ino;
                        row.marker_digest = identity.digest;
                        row.nonce = selected.nonce().map(str::to_owned);
                        row.volume_uuid = selected.volume_uuid().map(str::to_owned);
                    }
                }
            } else if row.selected || row.pending {
                row.selected = false;
                row.pending = false;
            }
        } else {
            row.selected = false;
            row.pending = false;
        }
        if let Some(proposed) = proposed {
            if row.root == proposed.root() {
                row.pending = true;
                matched_pending = true;
            }
        }
    }
    if proposed.is_none() {
        // The receipt is authoritative for this placement: a placement with
        // no prepared transition cannot still have a pending reference. This
        // is what clears a rolled-back preparation.
        for row in registry
            .rows
            .iter_mut()
            .filter(|row| row.checkout_id == checkout_id && row.member == member)
        {
            row.pending = false;
        }
    }
    if let Some(selected) = selected {
        if keep_selected && !matched_selected {
            let identity = root_identity(selected);
            if registry.rows.len() >= MAX_ROWS {
                mark_incomplete(registry, ROW_LIMIT)?;
            } else {
                let row = Row {
                    checkout_id: checkout_id.to_owned(),
                    checkout: checkout.to_path_buf(),
                    checkout_volume_uuid: checkout_volume_uuid.map(str::to_owned),
                    receipt: receipt_path.to_path_buf(),
                    member: member.to_owned(),
                    root: selected.root().to_path_buf(),
                    barge_id: None,
                    root_kind: selected.kind(),
                    volume_uuid: selected.volume_uuid().map(str::to_owned),
                    recipe: outputs::RECIPE_PUBLIC.to_owned(),
                    nonce: selected.nonce().map(str::to_owned),
                    generation: identity.generation(selected),
                    root_dev: identity.dev,
                    root_ino: identity.ino,
                    marker_digest: identity.digest,
                    selected: keep_selected,
                    pending: false,
                    pruned_ms: None,
                    reservation: None,
                    cancelling: None,
                };
                registry.rows.push(row);
            }
        }
    }
    if let Some(proposed) = proposed {
        if !matched_pending {
            if registry.rows.len() >= MAX_ROWS {
                mark_incomplete(registry, ROW_LIMIT)?;
            } else {
                let identity = root_identity(proposed);
                registry.rows.push(Row {
                    checkout_id: checkout_id.to_owned(),
                    checkout: checkout.to_path_buf(),
                    checkout_volume_uuid: checkout_volume_uuid.map(str::to_owned),
                    receipt: receipt_path.to_path_buf(),
                    member: member.to_owned(),
                    root: proposed.root().to_path_buf(),
                    barge_id: None,
                    root_kind: proposed.kind(),
                    volume_uuid: proposed.volume_uuid().map(str::to_owned),
                    recipe: outputs::RECIPE_PUBLIC.to_owned(),
                    nonce: proposed.nonce().map(str::to_owned),
                    generation: identity.generation(proposed),
                    root_dev: identity.dev,
                    root_ino: identity.ino,
                    marker_digest: identity.digest,
                    selected: false,
                    pending: true,
                    pruned_ms: None,
                    reservation: None,
                    cancelling: None,
                });
            }
        }
    }
    Ok(())
}

/// Whether `value` is a 128-bit lowercase-hex nonce.
pub fn is_nonce(value: &str) -> bool {
    hex32(value)
}

/// Publish a receipt's reservation reference. An indexed reservation is a
/// pending row carrying its transaction and nonce. A reservation whose
/// cancellation began is never republished, and a dropped reservation without
/// its cancellation journal is refused rather than read as non-selection.
fn note_reservation(
    registry: &mut Registry,
    receipt: &Receipt,
    receipt_path: &Path,
    checkout_volume_uuid: Option<String>,
    old_reservation: Option<&outputs::Reservation>,
) -> Result<(), String> {
    let checkout_id = receipt.checkout_id();
    // A reservation is root-level: every member of this checkout shares the
    // pending reference. New rows name the first sorted member (the legacy
    // `target` for a whole-target receipt).
    let member = receipt.links().first().map_or_else(
        || outputs::MEMBER.to_owned(),
        |placement| placement.member().to_owned(),
    );
    let member = member.as_str();
    let reserved = receipt.reserved();
    let current_id = reserved.map(|reserved| reserved.id.as_str());
    for row in registry
        .rows
        .iter_mut()
        .filter(|row| row.checkout_id == checkout_id)
    {
        let Some(id) = row.reservation.clone() else {
            continue;
        };
        if Some(id.as_str()) == current_id || row.cancelling.is_some() {
            continue;
        }
        if old_reservation.is_some_and(|old| old.id == id && old.root == row.root) {
            row.reservation = None;
            row.pending = false;
            continue;
        }
        // Consumed: the commit (or the prepared transition) now references
        // the reserved root itself.
        if receipt.links().iter().any(|placement| {
            placement
                .selected_ref()
                .is_some_and(|selected| selected.root() == row.root)
                || placement
                    .prepared_ref()
                    .is_some_and(|prepared| prepared.to.root() == row.root)
        }) {
            row.reservation = None;
            continue;
        }
        return Err(format!(
            "the receipt drops reservation {id} without its cancellation journal; refusing"
        ));
    }
    let Some(reserved) = reserved else {
        return Ok(());
    };
    if let Some(row) = registry
        .rows
        .iter_mut()
        .find(|row| row.checkout_id == checkout_id && row.root == reserved.root)
    {
        if row.cancelling.is_some() {
            return Err(format!(
                "reservation {} is being cancelled; refusing to republish it",
                reserved.id
            ));
        }
        row.reservation = Some(reserved.id.clone());
        if !row.selected {
            row.pending = true;
            row.nonce = Some(reserved.nonce.clone());
            row.generation = reserved.generation;
        }
        return Ok(());
    }
    if registry.rows.len() >= MAX_ROWS || (!registry.complete && !row_limit_recovered(registry)) {
        return Err("the output registry cannot record a new reservation; allow expiry to compact it or inspect `oxide outputs prune --dry-run`".to_owned());
    }
    registry.rows.push(Row {
        checkout_id: checkout_id.to_owned(),
        checkout: receipt.checkout().to_path_buf(),
        checkout_volume_uuid,
        receipt: receipt_path.to_path_buf(),
        member: member.to_owned(),
        root: reserved.root.clone(),
        barge_id: None,
        root_kind: reserved.kind,
        volume_uuid: reserved.volume_uuid.clone(),
        recipe: outputs::RECIPE_PUBLIC.to_owned(),
        nonce: Some(reserved.nonce.clone()),
        generation: reserved.generation,
        root_dev: None,
        root_ino: None,
        marker_digest: None,
        selected: false,
        pending: true,
        pruned_ms: None,
        reservation: Some(reserved.id.clone()),
        cancelling: None,
    });
    Ok(())
}

/// Binding validation of an exact surviving reservation: its row carries the
/// same transaction, nonce and root and no cancellation. An unrelated revision
/// advance never refuses.
pub fn validate_reservation(control: &Path, reserved: &outputs::Reservation) -> Result<(), String> {
    let registry = ready_registry(control)?;
    registry.validate()?;
    match registry
        .rows
        .iter()
        .find(|row| row.reservation.as_deref() == Some(reserved.id.as_str()))
    {
        Some(row) if row.cancelling.is_some() => Err("its cancellation began".to_owned()),
        Some(row)
            if row.nonce.as_deref() == Some(reserved.nonce.as_str())
                && row.root == reserved.root =>
        {
            Ok(())
        }
        Some(_) => Err("its registry row names another nonce or root".to_owned()),
        None => Err("no registry row backs it".to_owned()),
    }
}

/// First cancellation step, durable before the receipt drops the
/// reservation: the authority is invalidated and the revision advances.
/// Idempotent for the exact same transaction.
pub fn begin_cancel(control: &Path, reserved: &outputs::Reservation) -> Result<(), String> {
    let _registry = lock_registry_for_publication(control)?;
    let mut registry = ready_registry(control)?;
    registry.validate()?;
    let Some(row) = registry
        .rows
        .iter_mut()
        .find(|row| row.reservation.as_deref() == Some(reserved.id.as_str()))
    else {
        return Err(format!(
            "reservation {} has no registry row; it is kept",
            reserved.id
        ));
    };
    row.cancelling = Some(reserved.id.clone());
    row.pending = false;
    registry.bump()?;
    write_registry(control, &registry)
}

/// Last cancellation step, after the receipt committed without the
/// reservation: remove the abandoned row.
pub fn finish_cancel(control: &Path, reserved: &outputs::Reservation) -> Result<(), String> {
    let _registry = lock_registry_for_publication(control)?;
    let mut registry = ready_registry(control)?;
    registry.validate()?;
    registry
        .rows
        .retain(|row| row.cancelling.as_deref() != Some(reserved.id.as_str()));
    registry.bump()?;
    write_registry(control, &registry)
}

/// Replay of interrupted cancellations for one checkout whose receipt no
/// longer holds the reservation: finish exactly the recorded transactions.
pub fn finish_dropped_cancels(
    control: &Path,
    checkout_id: &str,
    current: Option<&str>,
) -> Result<(), String> {
    let _registry = lock_registry_for_publication(control)?;
    let mut registry = ready_registry(control)?;
    let before = registry.rows.len();
    registry.rows.retain(|row| {
        row.checkout_id != checkout_id
            || row.cancelling.is_none()
            || row.cancelling.as_deref() == current
    });
    if registry.rows.len() == before {
        return Ok(());
    }
    registry.bump()?;
    write_registry(control, &registry)
}

/// Set the sticky incompleteness marker, once, durably.
fn mark_incomplete(registry: &mut Registry, reason: &str) -> Result<(), String> {
    if registry.complete {
        registry.complete = false;
        registry.incomplete = Some(Incomplete {
            reason: reason.to_owned(),
            since_ms: process::now_ms(),
            transaction: registry.created_by.clone(),
        });
        registry.bump()?;
    }
    Ok(())
}

/// One selected root's identity as a registry row records it.
struct RecordedRoot {
    dev: Option<u64>,
    ino: Option<u64>,
    digest: Option<String>,
    /// The root's own marker facts — its nonce and immutable creation
    /// generation — when the marker is readable right now.
    marker: Option<(Option<String>, u64)>,
}

impl RecordedRoot {
    /// The generation a row records: the root's OWN immutable creation
    /// generation (oxide#218), never the selection's commit generation, which
    /// advances with every transition while the marker keeps the generation it
    /// was created at. A root with no readable marker (a future or an absent
    /// one) falls back to the selection's generation exactly as before.
    fn generation(&self, selected: &Selected) -> u64 {
        self.marker
            .as_ref()
            .map_or_else(|| selected.generation(), |(_, generation)| *generation)
    }

    /// Whether the root's own marker records exactly this placement's nonce and
    /// creation generation, so these facts describe the live root. A readable
    /// marker that records another nonce or generation is a SUPERSEDED
    /// placement — a version-1 receipt whose root/2 marker was upgraded under
    /// it during a migration — and that placement never overwrites the row's
    /// recorded history with a mixed identity. An unreadable or absent marker
    /// has no fact to contradict the placement and is recorded as before; the
    /// prune observation refuses an invalid marker on its own.
    fn describes(&self, selected: &Selected) -> bool {
        match &self.marker {
            Some((nonce, generation)) => {
                nonce.as_deref() == selected.nonce() && *generation == selected.generation()
            }
            None => true,
        }
    }
}

fn root_identity(selected: &Selected) -> RecordedRoot {
    use std::os::unix::fs::MetadataExt;

    let Ok(metadata) = fs::symlink_metadata(selected.root()) else {
        return RecordedRoot {
            dev: None,
            ino: None,
            digest: None,
            marker: None,
        };
    };
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return RecordedRoot {
            dev: None,
            ino: None,
            digest: None,
            marker: None,
        };
    }
    let read = outputs::read_prune_marker(selected.root()).ok();
    let digest = read.as_ref().map(|read| read.digest.clone());
    let marker = read.map(|read| {
        (
            read.marker.nonce().map(str::to_owned),
            read.marker.generation(),
        )
    });
    RecordedRoot {
        dev: Some(metadata.dev()),
        ino: Some(metadata.ino()),
        digest,
        marker,
    }
}

/// The checkout's volume UUID for a new marker (shared root/2 field).
pub fn checkout_volume_uuid(checkout: &Path) -> Option<String> {
    oxide_storage::storage::checkout_volume_uuid(checkout)
}

/// A root directory as observed now, through its own no-follow descriptor.
pub(crate) struct Observed {
    pub(crate) dev: u64,
    pub(crate) ino: u64,
    directory: File,
    volume: OnceCell<Option<String>>,
}

impl Observed {
    /// Open the real directory at `path`. A symlink, a file or a missing entry
    /// observes nothing.
    pub(crate) fn of(path: &Path) -> Option<Self> {
        use std::os::unix::fs::MetadataExt;

        let directory = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)
            .ok()?;
        let metadata = directory.metadata().ok()?;
        Some(Self {
            dev: metadata.dev(),
            ino: metadata.ino(),
            directory,
            volume: OnceCell::new(),
        })
    }

    /// The volume UUID of the directory's filesystem, read at most once.
    fn volume(&self) -> Option<&str> {
        self.volume
            .get_or_init(|| oxide_storage::storage::containing_volume_uuid(&self.directory))
            .as_deref()
    }

    /// Whether the recorded identity in `row` still names this root.
    fn names(&self, row: &Row) -> bool {
        names_same_root(
            row.root_dev,
            row.root_ino,
            row.volume_uuid.as_deref(),
            self.dev,
            self.ino,
            || self.volume().map(str::to_owned),
        )
    }
}

/// Whether a recorded root identity still names the root observed now.
///
/// A device number names a mount session, not a volume: macOS assigns a new one
/// each time a removable volume mounts. A recorded device therefore proves the
/// root only within the session that recorded it. After a remount, a root is
/// the same root when its recorded volume UUID and inode both still match. A
/// different or unknown volume UUID refuses, and so does a different inode. The
/// volume is read only when the device differs, so a same-session check stays
/// two integer comparisons. A row that recorded no device does not constrain
/// it, as before, and a remount needs a recorded inode to match.
fn names_same_root(
    recorded_dev: Option<u64>,
    recorded_ino: Option<u64>,
    recorded_volume: Option<&str>,
    dev: u64,
    ino: u64,
    volume: impl FnOnce() -> Option<String>,
) -> bool {
    if recorded_ino.is_some_and(|recorded| recorded != ino) {
        return false;
    }
    if recorded_dev.is_none_or(|recorded| recorded == dev) {
        return true;
    }
    recorded_ino.is_some()
        && recorded_volume.is_some_and(|recorded| {
            volume().is_some_and(|actual| actual.eq_ignore_ascii_case(recorded))
        })
}

/// Record the device each remounted root answers to now, under the registry
/// writer lock. Each root is observed and judged again here: a row changes only
/// when it still names that root by volume UUID and inode, and its marker digest
/// matches the row. Nothing is written when no device changed.
fn refresh_remounted(control: &Path, paths: &[PathBuf]) -> Result<(), String> {
    if paths.is_empty() {
        return Ok(());
    }
    let _guard = lock_registry(control)?;
    oxide_storage::lease::check_control_writer(control).map_err(|error| error.to_string())?;
    let mut current = ready_registry(control)?;
    let mut changed = false;
    for path in paths {
        let (Some(observed), Ok(read)) = (Observed::of(path), outputs::read_prune_marker(path))
        else {
            continue;
        };
        for row in current.rows.iter_mut().filter(|row| {
            row.root == *path
                && row.pruned_ms.is_none()
                && row.marker_digest.as_deref() == Some(read.digest.as_str())
        }) {
            if row.root_dev.is_some_and(|dev| dev != observed.dev) && observed.names(row) {
                row.root_dev = Some(observed.dev);
                changed = true;
            }
        }
    }
    if changed {
        current.bump()?;
        write_registry(control, &current)?;
    }
    Ok(())
}

fn write_registry(control: &Path, registry: &Registry) -> Result<(), String> {
    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

    registry.validate()?;
    let directory = registry_dir(control);
    ensure_private_dir(&directory)?;
    let bytes = serde_json::to_vec(registry).map_err(|error| error.to_string())?;
    if bytes.len() as u64 > MAX_REGISTRY_BYTES {
        return Err("the output registry reached its byte limit".to_owned());
    }
    let path = registry_path(control);
    let (temp, mut file) = loop {
        let seq = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let temp = directory.join(format!(".registry.tmp-{}-{seq}", std::process::id()));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&temp)
        {
            Ok(file) => break (temp, file),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(format!("cannot write {}: {error}", temp.display())),
        }
    };
    let written = file
        .write_all(&bytes)
        .and_then(|()| disk_sync::file(&file, "output registry"));
    if let Err(error) = written {
        let _ = fs::remove_file(&temp);
        return Err(format!("cannot write {}: {error}", temp.display()));
    }
    drop(file);
    fs::rename(&temp, &path).map_err(|error| {
        let _ = fs::remove_file(&temp);
        format!("cannot publish the output registry: {error}")
    })?;
    sync_directory(&directory)
}

/// Test-only seeding for the outputs fixtures: a ready, empty registry with a
/// fresh transaction identity. Product code never creates one this way.
#[cfg(test)]
pub(crate) fn seed_test_registry(control: &Path) -> Result<(), String> {
    if read_registry(control)?.is_some() {
        return Ok(());
    }
    ensure_private_dir(&registry_dir(control))?;
    let transaction = fresh_nonce()?;
    match create_or_validate_registry(control, &transaction, true) {
        Ok(()) => Ok(()),
        // Another test thread won the exclusive creation.
        Err(_) if read_registry(control)?.is_some() => Ok(()),
        Err(reason) => Err(reason),
    }
}

/// Test-only view of registry rows: root, selected, pending.
#[cfg(test)]
pub(crate) fn test_rows(control: &Path) -> Result<Vec<(PathBuf, bool, bool)>, String> {
    let registry = ready_registry(control)?;
    Ok(registry
        .rows
        .iter()
        .map(|row| (row.root.clone(), row.selected, row.pending))
        .collect())
}

/// The removable registration a caller already read, if the caller read one.
/// Re-reading it for every root was most of a preview's per-root cost.
#[derive(Clone, Copy)]
enum Registered<'a> {
    /// Read it now.
    Fresh,
    /// A pass read it already, possibly finding none registered.
    Known(Option<&'a crate::removable::Registration>),
}

/// A separate account per physical output location keeps the declaration
/// literally `oxide/outputs`, including checkout-local roots. The identity is
/// the location's stable path, not whether a removable drive is present today.
fn output_area_config(
    control: &Path,
    selected: &Selected,
    registered: Registered<'_>,
) -> Result<(PathBuf, AreaConfig), String> {
    let parent = selected
        .root()
        .parent()
        .ok_or("an output root has no parent")?;
    let (mount, folder) = output_area_location(control, selected, parent, registered)?;
    let account = output_account(control, parent);
    let uuid = if oxide_storage::storage::is_drive_mount_point(&mount) {
        selected.volume_uuid.clone()
    } else {
        None
    };
    Ok((
        account,
        AreaConfig::new("outputs", &mount, "outputs")
            .uuid(uuid)
            .folder(folder)
            .floor_bytes(0),
    ))
}

pub(crate) fn output_account(control: &Path, parent: &Path) -> PathBuf {
    let location = sha256_hex(parent.as_os_str().as_encoded_bytes());
    control.join("output-storage").join(location)
}

/// The mount point and the area folder an output root's parent names. An
/// external root sits under the registered outputs directory, which may be
/// nested (oxide#362): the folder is that relative path and the mount is the
/// registration's. A root outside the registration keeps only the default
/// single `oxide-outputs` folder, and anything else refuses.
fn output_area_location(
    control: &Path,
    selected: &Selected,
    parent: &Path,
    registered: Registered<'_>,
) -> Result<(PathBuf, String), String> {
    if selected.kind == RootKind::External {
        let read;
        let registration: Option<&crate::removable::Registration> = match registered {
            Registered::Fresh => {
                read = crate::removable::read_registration(control)?;
                read.as_ref()
            }
            Registered::Known(registration) => registration,
        };
        if let Some(registration) = registration {
            let outputs = registration.mount_point.join(registration.outputs_dir());
            if parent == outputs {
                return Ok((
                    registration.mount_point.clone(),
                    registration.outputs_dir().to_owned(),
                ));
            }
        }
    }
    let mount = parent.parent().ok_or("an output area has no mount")?;
    let folder = parent
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or("an output area folder is not UTF-8")?;
    if selected.kind == RootKind::External && folder != crate::outputs::EXTERNAL_DIR {
        return Err(format!(
            "output root {} is not under the registered outputs directory",
            selected.root().display()
        ));
    }
    Ok((mount.to_path_buf(), folder.to_owned()))
}

fn output_area(control: &Path, selected: &Selected) -> Result<barge::Area, String> {
    let (account, config) = output_area_config(control, selected, Registered::Fresh)?;
    Storage::open(&account)?.declare(&config)
}

/// Inventory for identity and protection only. Callers may hold admission.
fn output_roots(area: &barge::Area) -> Result<Vec<barge::RootInfo>, String> {
    let listing = area
        .list_without_bytes()
        .map_err(|error| error.to_string())?;
    #[cfg(test)]
    observe_output_listing(&listing);
    Ok(listing.roots)
}

#[cfg(test)]
thread_local! {
    static OUTPUT_LISTINGS: std::cell::Cell<Option<(usize, usize)>> = const {
        std::cell::Cell::new(None)
    };
}

#[cfg(test)]
fn observe_output_listing(listing: &barge::Listing) {
    OUTPUT_LISTINGS.with(|counts| {
        if let Some((calls, sized)) = counts.get() {
            // Every root in the regression has nonempty contents. Measuring
            // one produces bytes (or an approximation on an incomplete walk).
            let measured = listing
                .roots
                .iter()
                .filter(|root| root.bytes != 0 || root.bytes_approximate)
                .count();
            counts.set(Some((calls + 1, sized + measured)));
        }
    });
}

#[cfg(test)]
pub(crate) fn count_output_listings<T>(action: impl FnOnce() -> T) -> (T, (usize, usize)) {
    OUTPUT_LISTINGS.with(|counts| {
        assert!(counts.replace(Some((0, 0))).is_none());
        let result = action();
        (result, counts.take().unwrap())
    })
}

fn output_id(root: &Path, generation: u64) -> String {
    sha256_hex(format!("{}:{generation}", root.display()).as_bytes())
}

/// Re-pin an already owned Barge identity without using mutable Oxide marker
/// fields as new storage authority. A first import requires the Oxide marker
/// and selection to agree; a retired ID can never re-import its former path.
/// An imported output root. `pinned` is true only when Barge already protects
/// the root: its inventory showed a pin, or its pin record is present. The
/// caller then skips the pin write; every other case reports `false` and pins.
struct Imported {
    area: barge::Area,
    id: String,
    pinned: bool,
}

/// Whether Barge protects a root with its durable pin record, at
/// `<root parent>/.barge/pins/<id>.json`. Only `NotFound` means unpinned;
/// any other inspection error fails closed so `pin_selected` never skips
/// `area.pin(...)` on an unknown state. A root without a parent answers
/// `Ok(false)` so the caller pins and surfaces the error.
fn pin_record_exists(root: &Path, id: &str) -> Result<bool, String> {
    let Some(parent) = root.parent() else {
        return Ok(false);
    };
    let record = parent
        .join(".barge")
        .join("pins")
        .join(format!("{id}.json"));
    match fs::symlink_metadata(&record) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!(
            "cannot inspect Barge pin record {}: {error}",
            record.display()
        )),
    }
}

/// Pin a selected root unless Barge already protects it. A second pin only
/// rewrites the pin record and its timestamp.
fn pin_selected(imported: &Imported) -> Result<(), String> {
    if imported.pinned {
        return Ok(());
    }
    imported
        .area
        .pin(&imported.id, "selected by an Oxide output receipt")
        .map_err(|error| error.to_string())
}

/// `registry` is the caller's single read of the registry for this command.
fn import_output(
    control: &Path,
    registry: Option<&Registry>,
    checkout: &Path,
    checkout_id: &str,
    selected: &Selected,
) -> Result<Imported, String> {
    let identity = recorded_output_identity(control, registry, selected.root())?;
    if identity == Some(retired::Identity::Retired) {
        return Err("a retired output generation cannot adopt its old path".to_owned());
    }
    let area = output_area(control, selected)?;
    if let Some(retired::Identity::Barge(id)) = identity {
        let root = area.resolve(&id).map_err(|error| {
            format!("the recorded Barge output generation is unavailable: {error}")
        })?;
        if root.path != selected.root() {
            return Err("the recorded Barge output ID moved".to_owned());
        }
        // This path reads no inventory. Its pin state comes from the pin
        // record's presence alone, which is cheap and never a listing.
        let pinned = pin_record_exists(&root.path, &id)?;
        return Ok(Imported { area, id, pinned });
    }
    // The Barge marker and account can already own this path even before
    // its first Oxide index row is committed. Re-pinning it is conservative;
    // the caller still validates every Oxide link and marker before use.
    let existing = output_roots(&area)?
        .into_iter()
        .find(|root| root.path == selected.root());
    if let Some(root) = existing {
        return Ok(Imported {
            area,
            id: root.id,
            pinned: root.pinned,
        });
    }
    let marker = outputs::read_marker_for_prune(selected.root())?;
    if !marker.is_owned_by(checkout, checkout_id)
        || marker.kind() != selected.kind()
        || marker.volume_uuid() != selected.volume_uuid()
        || selected
            .nonce()
            .is_some_and(|nonce| marker.nonce() != Some(nonce))
    {
        return Err(format!(
            "{} has a foreign output identity; retained",
            selected.root().display()
        ));
    }
    let id = output_id(selected.root(), marker.generation());
    let folder = selected
        .root()
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or("an output root folder is not UTF-8")?;
    // Resolve first: an existing matching import keeps exactly its path.
    match area.resolve(&id) {
        Ok(root) if root.path == selected.root() => {}
        Ok(_) => return Err("the output ID resolves to another path".to_owned()),
        Err(error) if error.kind() == barge::ErrorKind::NotFound => {
            area.adopt_root(folder, "outputs", &id)
                .map_err(|error| error.to_string())?;
        }
        Err(error) => return Err(error.to_string()),
    }
    Ok(Imported {
        area,
        id,
        pinned: false,
    })
}

fn pin_references(control: &Path, receipt: &Receipt, registry: &Registry) -> Result<(), String> {
    let expired = read_recovery(control, receipt.checkout_id())?;
    for placement in receipt.links() {
        for (selected, pending) in placement
            .selected_ref()
            .filter(|_| receipt.holds_selection())
            .map(|selected| (selected, false))
            .into_iter()
            .chain(
                placement
                    .prepared_ref()
                    .map(|prepared| (&prepared.to, true)),
            )
        {
            match fs::symlink_metadata(selected.root()) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.to_string()),
                Ok(_) => {}
            }
            let no_store_marker =
                fs::symlink_metadata(selected.root().join(oxide_storage::storage::ROOT_MARKER))
                    .is_err();
            if (pending || no_store_marker)
                && fs::symlink_metadata(selected.root().join(outputs::MARKER))
                    .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
            {
                continue;
            }
            // A copied marker at a retired path cannot restore the old
            // selection while the receipt relinks its members elsewhere.
            if !pending
                && expired.contains(selected)
                && needs_successor(control, receipt, selected)?
            {
                continue;
            }
            let imported = import_output(
                control,
                Some(registry),
                receipt.checkout(),
                receipt.checkout_id(),
                selected,
            )?;
            pin_selected(&imported)?;
        }
    }
    Ok(())
}

/// Pin the newly established root before a member link can expose it.
pub(crate) fn pin_output(
    control: &Path,
    checkout: &Path,
    checkout_id: &str,
    selected: &Selected,
) -> Result<(), String> {
    let registry = read_registry(control)?;
    let imported = import_output(control, registry.as_ref(), checkout, checkout_id, selected)?;
    pin_selected(&imported)?;
    record_import(control, selected.root(), &imported.id)
}

/// Release old selections only after their replacement receipt is durable.
/// A crash before this step leaves an extra pin, never an exposed selection.
pub(crate) fn finish_receipt(control: &Path, receipt: &Receipt) -> Result<(), String> {
    let registry = ready_registry(control)?;
    for row in registry.rows.iter().filter(|row| {
        row.checkout_id == receipt.checkout_id()
            && !row.selected
            && !row.pending
            && row.reservation.is_none()
            && row.pruned_ms.is_none()
    }) {
        if registry
            .rows
            .iter()
            .any(|other| other.root == row.root && other.live())
        {
            continue;
        }
        let Some(id) = row.barge_id.as_deref() else {
            continue;
        };
        let selected = row.to_selected();
        match output_area(control, &selected) {
            Ok(area) => match area.unpin(id) {
                Ok(()) => {}
                Err(error) if error.kind() == barge::ErrorKind::NotFound => {}
                Err(error) => eprintln!("warning: retained old output pin {id}: {error}"),
            },
            Err(error) => eprintln!("warning: retained old output pin {id}: {error}"),
        }
    }
    Ok(())
}

/// Command holds use the same Barge roots as pruning. Descriptors survive the
/// real child exec; a child that closes them leaves this cooperative contract.
pub(crate) fn hold_outputs(
    control: &Path,
    receipt: &Receipt,
    uses_link: impl Fn(&str) -> bool,
) -> Result<Vec<barge::Hold>, String> {
    let mut held = Vec::new();
    let mut ids = std::collections::HashSet::new();
    let registry = read_registry(control)?;
    for selected in receipt
        .links()
        .iter()
        .filter(|placement| uses_link(placement.member()))
        .filter_map(|placement| placement.selected_ref())
    {
        if !receipt.holds_selection() || !ids.insert(selected.root().to_path_buf()) {
            continue;
        }
        let imported = import_output(
            control,
            registry.as_ref(),
            receipt.checkout(),
            receipt.checkout_id(),
            selected,
        )?;
        pin_selected(&imported)?;
        let owner_lock = imported
            .area
            .try_hold(&imported.id, barge::Mode::Shared)
            .map_err(|error| error.to_string())?
            .ok_or("the output root is held exclusively")?;
        held.push(
            owner_lock
                .into_inheritable()
                .map_err(|error| error.to_string())?,
        );
    }
    Ok(held)
}

#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PlannedRoot {
    area: String,
    id: String,
    path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    expiry: Option<expiry::Proof>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Preview {
    version: String,
    registry_revision: u64,
    /// How much of the candidate set this pass reached. Defaulted so an older
    /// plan still deserializes and is refused by its version alone.
    #[serde(default)]
    coverage: Coverage,
    /// Where a bounded pass stopped; the next one continues from here.
    #[serde(default)]
    resume: Resume,
    /// Roots whose recorded device belonged to an earlier mount session, which
    /// this pass re-established by volume UUID and inode. Applying the plan
    /// records each one's current device under the registry writer lock.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    remounted: Vec<PathBuf>,
    roots: Vec<PlannedRoot>,
}

/// A bounded pass's stopping point. The area names the last area it finished
/// listing, and the root the last candidate it examined; the next pass continues
/// after both instead of repeating the same prefix.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Resume {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    area: Option<AreaKey>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    root: Option<RootKey>,
}

/// One preview pass's reach into the candidate roots. A plan is complete only
/// when the pass examined every candidate it found.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Coverage {
    /// Candidate roots whose ownership, activity and custody were checked.
    examined: usize,
    /// Candidate roots the pass found but did not examine. A lower bound when
    /// `inventory` is set, because areas the pass never reached hold roots it
    /// could not count.
    deferred: usize,
    /// Why the pass did not account for every output area, when it did not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    inventory: Option<InventoryGap>,
}

/// Why a pass did not account for every output area. A pass can meet more than
/// one; the most actionable cause is the one it reports.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum InventoryGap {
    /// The pass's time budget ended before every declared area was listed.
    Window,
    /// The account cap ended the enumeration.
    AccountCap,
    /// An output account or area could not be read or listed.
    Unreadable,
}

/// Record why a pass fell short, keeping the most actionable cause when it
/// meets several.
fn note_gap(current: Option<InventoryGap>, next: InventoryGap) -> InventoryGap {
    current.map_or(next, |current| current.max(next))
}

impl Coverage {
    fn complete(&self) -> bool {
        self.deferred == 0 && self.inventory.is_none()
    }

    fn total(&self) -> usize {
        self.examined + self.deferred
    }
}

/// The operator-facing coverage line. A plan cut short says so, with how many
/// roots it examined, how many it left for a later pass and why it could not
/// account for every area.
fn coverage_line(coverage: &Coverage) -> String {
    if coverage.complete() {
        return format!("oxide: examined {} output root(s)", coverage.examined);
    }
    let suffix = match coverage.inventory {
        Some(InventoryGap::Window) => "; the time budget ended before every output area was listed",
        Some(InventoryGap::AccountCap) => "; the account limit ended the area listing",
        Some(InventoryGap::Unreadable) => "; an output account or area could not be read",
        None => "",
    };
    format!(
        "oxide: the plan is partial: examined {ex} of {total} output root(s); {deferred} deferred to a later pass{suffix}",
        ex = coverage.examined,
        total = coverage.total(),
        deferred = coverage.deferred,
    )
}

/// A candidate root's position in a pass's stable `(path, id)` scan order.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RootKey {
    path: PathBuf,
    id: String,
}

impl RootKey {
    fn of(listed: &barge::RootInfo) -> Self {
        Self::of_root(&listed.path, &listed.id)
    }

    fn of_root(path: &Path, id: &str) -> Self {
        Self {
            path: path.to_path_buf(),
            id: id.to_owned(),
        }
    }
}

/// A declared output area's position in a pass's stable walk order. An area marks
/// its parent because every Oxide output area shares one label.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AreaKey {
    parent: PathBuf,
    label: String,
}

impl AreaKey {
    fn new(parent: &Path, area: &barge::Area) -> Self {
        Self {
            parent: parent.to_path_buf(),
            label: area.key().label(),
        }
    }
}

/// What Barge did with one planned root.
enum Disposition {
    /// The root and its trash copy are gone.
    Removed,
    /// The root left its path, but its trash copy could not be deleted. Its
    /// bytes still exist and free no space; the registry settles it anyway.
    MovedToTrash(String),
}

fn evict_indexed(
    internal: &Store,
    registry: &Registry,
    planned: &PlannedRoot,
) -> Result<Disposition, String> {
    let control = internal.owner_control();
    let row = registry
        .rows
        .iter()
        .find(|row| {
            row.root == planned.path && row.barge_id.as_deref() == Some(&planned.id) && !row.live()
        })
        .ok_or("the planned Barge identity is no longer recorded; retained")?;
    if registry.rows.iter().any(|other| {
        other.root == planned.path && other.barge_id.as_ref().is_some_and(|id| id != &planned.id)
    }) {
        return Err("the recorded Barge identity changed; retained".to_owned());
    }
    let _use_gate = internal
        .try_lock_output_expiry(&row.checkout)?
        .ok_or("the checkout is preparing or using outputs")?;
    let _binding = internal
        .try_lock_binding(&row.checkout)?
        .ok_or("the checkout is binding outputs")?;
    let known = expiry::released_checkout_known(row, &expiry::Lookups::new(control));
    if !known || !internal.output_expiry_is_quiet(&row.checkout)? {
        return Err("checkout location or writer closure is unknown".to_owned());
    }
    let (account, config) = output_area_config(control, &row.to_selected(), Registered::Fresh)?;
    let area = Storage::open(&account)?
        .existing_area(&config)?
        .ok_or("the output area disappeared")?;
    if area.key().label() != planned.area
        || area
            .resolve(&planned.id)
            .map_err(|error| error.to_string())?
            .path
            != planned.path
    {
        return Err("the planned Barge identity changed; retained".to_owned());
    }
    retired::remember(control, &planned.path, Some(&planned.id))?;
    evict_barge(&area, &planned.id)
}

fn evict_barge(area: &barge::Area, id: &str) -> Result<Disposition, String> {
    // The supplier must validate this ID's current marker under its locks
    // through rename; an outer path check cannot supply that authority.
    match area.evict(id) {
        Ok(evicted) if evicted.deleted => Ok(Disposition::Removed),
        Ok(evicted) => Ok(Disposition::MovedToTrash(
            evicted
                .kept_reason
                .unwrap_or_else(|| "reason unknown".to_owned()),
        )),
        // The same post-rename failure the pool settles: the root has left its
        // path, so the registry must not keep referencing it.
        Err(error) if oxide_storage::storage::eviction_moved(&error) => {
            Ok(Disposition::MovedToTrash(error.to_string()))
        }
        Err(error) => Err(error.to_string()),
    }
}

fn row_limit_recovered(registry: &Registry) -> bool {
    registry.rows.len() < MAX_ROWS && registry.incomplete.as_ref().is_some_and(|why| {
        why.reason == ROW_LIMIT || why.reason == "the receipt seed was incomplete (the receipt seed reached the registry row limit)"
    })
}

/// Compact only the observed rows. A concurrent reservation or republished
/// receipt can change a row while the worker is outside admission.
fn compact(
    control: &Path,
    observed: &Registry,
    absent: &std::collections::HashSet<PathBuf>,
    moved: &HashMap<PathBuf, String>,
    deadline: Instant,
) -> Result<(), String> {
    if absent.is_empty()
        && moved.is_empty()
        && !observed.rows.iter().any(|row| row.pruned_ms.is_some())
        && !row_limit_recovered(observed)
    {
        return Ok(());
    }
    // Persist the rename result for all candidates, including those that
    // never had a row. A copied Barge marker cannot undo known retirement.
    for root in moved.keys() {
        retired::remember(control, root, None)?;
    }
    let mut removable = HashMap::<&Path, Vec<&Row>>::new();
    for row in &observed.rows {
        // Eviction already saved the identity before releasing any pin. A
        // vanished indexed root may have disappeared outside Oxide, so save
        // its evidence here before admitting that row to compaction.
        let moved_here = moved
            .get(&row.root)
            .is_some_and(|id| row.barge_id.as_ref().is_none_or(|recorded| recorded == id));
        if !moved_here {
            if row.pruned_ms.is_none() && !absent.contains(&row.root) {
                continue;
            }
            if row.pruned_ms.is_some() || row.barge_id.is_some() || row.marker_digest.is_some() {
                if Instant::now() >= deadline {
                    continue;
                }
                retired::remember(control, &row.root, None)?;
            }
        }
        removable.entry(&row.root).or_default().push(row);
    }
    let _guard = lock_registry(control)?;
    oxide_storage::lease::check_control_writer(control).map_err(|error| error.to_string())?;
    let mut current = ready_registry(control)?;
    let before = current.rows.len();
    current.rows.retain(|row| {
        !removable
            .get(row.root.as_path())
            .is_some_and(|rows| rows.contains(&row))
    });
    let limit_recovered = row_limit_recovered(&current);
    if limit_recovered {
        current.complete = true;
        current.incomplete = None;
    }
    if current.rows.len() != before || limit_recovered {
        current.bump()?;
        write_registry(control, &current)?;
    }
    Ok(())
}

/// What one application of a plan did.
#[derive(Debug)]
struct Applied {
    /// Planned roots this pass did not free: kept, or moved to trash.
    not_freed: usize,
    /// The deadline stopped the pass before the plan's last root, so the roots
    /// after `last` were never attempted.
    cut: bool,
    /// The last planned root this pass attempted.
    last: Option<RootKey>,
}

fn apply_plan(
    internal: &Store,
    registry: &Registry,
    plan: &Preview,
    policy: expiry::Policy,
    deadline: Instant,
    report: bool,
) -> Result<Applied, String> {
    let control = internal.owner_control();
    // The absent-root scan gets its own slice of the window, so a slow one cannot
    // leave the eviction loop with no time at all.
    let absent = expiry::absent_rows(registry, deadline.min(Instant::now() + ABSENT_SCAN_TIME));
    let mut moved = HashMap::new();
    let mut not_freed = 0;
    let mut cut = false;
    let mut last = None;
    for (index, root) in plan.roots.iter().enumerate() {
        // An application always attempts its first planned root, the way a
        // listing pass always lists one area: a pass that begins with no time
        // left must still settle a root and move the walk, or a store where the
        // window is always spent before eviction would never free anything.
        if index > 0 && Instant::now() >= deadline {
            not_freed += plan.roots.len() - index;
            cut = true;
            break;
        }
        last = Some(RootKey::of_root(&root.path, &root.id));
        let result = match &root.expiry {
            Some(proof) => expiry::evict(internal, registry, root, proof, policy),
            None => evict_indexed(internal, registry, root),
        };
        match result {
            Ok(Disposition::Removed) => {
                moved.insert(root.path.clone(), root.id.clone());
                if report {
                    println!("{}: removed", root.path.display());
                }
            }
            Ok(Disposition::MovedToTrash(reason)) => {
                moved.insert(root.path.clone(), root.id.clone());
                not_freed += 1;
                if report {
                    println!(
                        "{}: moved to trash; deletion failed: {reason}",
                        root.path.display()
                    );
                }
            }
            Err(error) => {
                not_freed += 1;
                if report {
                    eprintln!("oxide: kept {}: {error}", root.path.display());
                }
            }
        }
    }
    refresh_remounted(control, &plan.remounted).map_err(|error| {
        format!("the remounted output identities could not be recorded: {error}")
    })?;
    compact(control, registry, &absent, &moved, deadline).map_err(|error| {
        format!("Barge moved {} output root(s), but the output registry could not be published: {error}", moved.len())
    })?;
    Ok(Applied {
        not_freed,
        cut,
        last,
    })
}

#[cfg(test)]
pub(crate) fn expire_for_test(internal: &Store, now_ms: u64) -> usize {
    let control = internal.owner_control();
    let registry = ready_registry(control).unwrap();
    let policy = expiry::Policy {
        now_ms,
        ttl_days: 7,
    };
    let deadline = Instant::now() + SNAPSHOT_TIME;
    let plan = expiry::preview(control, &registry, policy, &expiry::Pass::until(deadline));
    assert_eq!(
        apply_plan(internal, &registry, &plan, policy, deadline, false)
            .unwrap()
            .not_freed,
        0
    );
    plan.roots.len()
}

/// One accepted command shape. Parsing happens before any store is opened, so
/// a malformed invocation changes nothing.
enum Command<'a> {
    DryRun,
    Apply { path: &'a str, sha256: &'a str },
}

const USAGE: &str = "usage: oxide outputs prune --dry-run | --plan FILE --plan-sha256 HEX";

fn parse_command<'a>(words: &[&'a str]) -> Result<Command<'a>, String> {
    match words {
        ["prune", "--dry-run"] => Ok(Command::DryRun),
        ["prune", "--plan", path, "--plan-sha256", sha256] => Ok(Command::Apply { path, sha256 }),
        _ => Err(USAGE.to_owned()),
    }
}

pub fn run(args: &[std::ffi::OsString]) -> Result<u8, String> {
    let words = args
        .iter()
        .map(|word| word.to_str().ok_or("arguments must be UTF-8"))
        .collect::<Result<Vec<_>, _>>()?;
    if matches!(words.as_slice(), ["prune", "--help" | "-h"]) {
        println!("usage: oxide outputs prune --dry-run\n       oxide outputs prune --plan FILE --plan-sha256 HEX\n\nBarge reclaims idle output roots after the checkout disappears or the configured idle TTL passes.");
        return Ok(0);
    }
    let command = parse_command(&words)?;
    let settings = store::settings()?;
    let internal = Store::open_recorded(&settings)?
        .ok_or("no internal pool exists; run a building oxide command first")?;
    let control = internal.owner_control();
    let registry = require_ready(&internal, control)?;
    let policy = expiry::Policy::current(settings.output_ttl_days);
    match command {
        Command::DryRun => {
            // An operator command examines every candidate, then says how far it
            // got. A bounded pass that stopped early must never look complete.
            let planned = expiry::preview(
                control,
                &registry,
                policy,
                &expiry::Pass::until(Instant::now() + EXPLICIT_PRUNE_TIME),
            );
            let bytes = serde_json::to_vec_pretty(&planned).map_err(|error| error.to_string())?;
            println!("{}", String::from_utf8_lossy(&bytes));
            eprintln!("{}", coverage_line(&planned.coverage));
            eprintln!("plan-sha256: {}", sha256_hex(&bytes));
            Ok(0)
        }
        Command::Apply { path, sha256 } => {
            let mut given = Vec::new();
            File::open(path)
                .and_then(|file| file.take(MAX_PLAN_BYTES + 1).read_to_end(&mut given))
                .map_err(|error| error.to_string())?;
            if given.len() as u64 > MAX_PLAN_BYTES {
                return Err("the output prune plan exceeds its byte limit".to_owned());
            }
            let given = given.strip_suffix(b"\n").unwrap_or(&given);
            if sha256_hex(given) != sha256 {
                return Err(
                    "the output prune plan does not match its SHA-256; take a new preview"
                        .to_owned(),
                );
            }
            let planned: Preview = serde_json::from_slice(given)
                .map_err(|error| format!("the output prune plan is invalid: {error}"))?;
            if planned.version != PLAN_VERSION {
                return Err(format!(
                    "the output prune plan is {}; this Oxide writes {PLAN_VERSION} and cannot apply it",
                    planned.version
                ));
            }
            if !planned.coverage.complete() {
                eprintln!(
                    "oxide: applying a partial plan: it examined {} of {} output root(s) when it was taken",
                    planned.coverage.examined,
                    planned.coverage.total()
                );
            }
            // Each named root is re-verified under its checkout locks, so a
            // plan taken earlier still cannot release a root that changed.
            let applied = apply_plan(
                &internal,
                &registry,
                &planned,
                policy,
                Instant::now() + EXPLICIT_PRUNE_TIME,
                true,
            )?;
            if applied.not_freed == 0 {
                return Ok(0);
            }
            eprintln!(
                "oxide: {} planned root(s) were not freed{}",
                applied.not_freed,
                if applied.cut {
                    "; the run reached its time budget"
                } else {
                    ""
                }
            );
            Ok(1)
        }
    }
}

pub fn status_lines(control: &Path) -> Vec<String> {
    match read_registry(control) {
        Ok(Some(registry)) => vec![format!(
            "outputs: {} references; pruning uses Barge holds and pins",
            registry.rows.len()
        )],
        Ok(None) => vec!["outputs: no selections recorded".to_owned()],
        Err(reason) => vec![format!("outputs: unavailable ({reason})")],
    }
}

#[cfg(test)]
pub(crate) fn test_output_storage(control: &Path, selected: &Selected) -> (barge::Area, String) {
    let area = output_area(control, selected).unwrap();
    let id = output_roots(&area)
        .unwrap()
        .into_iter()
        .find(|root| root.path == selected.root())
        .unwrap()
        .id;
    (area, id)
}

/// Fill the adoption fixture's area with roots and live registry rows, some
/// written before Barge IDs were recorded. Return the expected identities.
#[cfg(test)]
pub(crate) fn seed_output_neighbors(
    control: &Path,
    selected: &Selected,
    count: usize,
) -> HashMap<PathBuf, String> {
    let area = output_area(control, selected).unwrap();
    let mut registry = ready_registry(control).unwrap();
    let mut expected = HashMap::new();
    for index in 0..count {
        let root = area.create_root("neighbor").unwrap();
        fs::create_dir(root.path.join("debug")).unwrap();
        fs::write(root.path.join("debug/payload"), [42; 4096]).unwrap();
        let checkout = control.join(format!("neighbor-{index}"));
        let checkout_id = sha256_hex(checkout.as_os_str().as_encoded_bytes());
        registry.rows.push(Row {
            receipt: outputs::receipt_path_public(control, &checkout_id),
            checkout_id,
            checkout,
            checkout_volume_uuid: None,
            member: "debug".to_owned(),
            root: root.path.clone(),
            barge_id: (index % 2 == 0).then(|| root.id.clone()),
            root_kind: selected.kind(),
            volume_uuid: selected.volume_uuid().map(str::to_owned),
            recipe: outputs::RECIPE_PUBLIC.to_owned(),
            nonce: None,
            generation: 1,
            root_dev: None,
            root_ino: None,
            marker_digest: None,
            selected: true,
            pending: false,
            pruned_ms: None,
            reservation: None,
            cancelling: None,
        });
        expected.insert(root.path, root.id);
    }
    write_registry(control, &registry).unwrap();
    // Positive control: the same inventory observer sees every sized root
    // when Barge is asked to measure the fixture.
    let ((), counts) = count_output_listings(|| observe_output_listing(&area.list().unwrap()));
    assert_eq!(counts, (1, count));
    expected
}

#[cfg(test)]
pub(crate) fn assert_output_neighbors(control: &Path, expected: &HashMap<PathBuf, String>) {
    let registry = ready_registry(control).unwrap();
    let mut matched = 0;
    for row in &registry.rows {
        if let Some(id) = expected.get(&row.root) {
            assert_eq!(row.barge_id.as_ref(), Some(id));
            assert_eq!(
                fs::read(row.root.join("debug/payload")).unwrap(),
                [42; 4096]
            );
            matched += 1;
        }
    }
    assert_eq!(matched, expected.len());
}

fn recorded_output_identity(
    control: &Path,
    registry: Option<&Registry>,
    root: &Path,
) -> Result<Option<retired::Identity>, String> {
    if let Some(registry) = registry {
        if registry
            .rows
            .iter()
            .any(|row| row.root == root && row.pruned_ms.is_some())
        {
            return Ok(Some(retired::Identity::Retired));
        }
    }
    if let Some(identity) = retired::read(control, root)? {
        return Ok(Some(identity));
    }
    let id = registry.and_then(|registry| {
        registry
            .rows
            .iter()
            .filter(|row| row.root == root)
            .find_map(|row| row.barge_id.clone())
    });
    Ok(id.map(retired::Identity::Barge))
}

/// A seeded legacy row can authorize the first Barge import only while its
/// original directory and marker remain. A copied marker is insufficient.
fn legacy_identity_matches(registry: Option<&Registry>, selected: &Selected) -> bool {
    let Some(registry) = registry else {
        return false;
    };
    let current = root_identity(selected);
    if current.digest.is_none() || current.dev.is_none() || current.ino.is_none() {
        return false;
    }
    let Some(observed) = Observed::of(selected.root()) else {
        return false;
    };
    registry.rows.iter().any(|row| {
        row.root == selected.root()
            && row.barge_id.is_none()
            && row.pruned_ms.is_none()
            && row.root_dev.is_some()
            && row.root_ino.is_some()
            && row.marker_digest == current.digest
            && observed.names(row)
    })
}

/// Whether an earlier owned generation needs a fresh path. Compaction can
/// remove its rows, but the recorded Barge ID must still resolve exactly.
pub(crate) fn needs_successor(
    control: &Path,
    receipt: &Receipt,
    selected: &Selected,
) -> Result<bool, String> {
    let registry = read_registry(control)?;
    let root = selected.root();
    match recorded_output_identity(control, registry.as_ref(), root)? {
        Some(retired::Identity::Retired) => return Ok(true),
        Some(retired::Identity::Barge(id)) => {
            return match output_area(control, selected)?.resolve(&id) {
                Ok(found) => Ok(found.path != root),
                Err(error) if error.kind() == barge::ErrorKind::NotFound => Ok(true),
                Err(error) => Err(error.to_string()),
            };
        }
        None => {}
    }
    if receipt.knows_root(root) {
        return match fs::symlink_metadata(root.join(oxide_storage::storage::ROOT_MARKER)) {
            Ok(_) => Ok(!output_roots(&output_area(control, selected)?)?
                .iter()
                .any(|known| known.path == root)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Ok(!legacy_identity_matches(registry.as_ref(), selected))
            }
            Err(error) => Err(error.to_string()),
        };
    }
    Ok(registry.as_ref().is_some_and(|registry| {
        registry.rows.iter().any(|row| {
            row.root == root
                && row.marker_digest.is_some()
                && fs::symlink_metadata(root.join(outputs::MARKER))
                    .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
        })
    }))
}

/// Refuse to create a marker or directory at a previously materialized path.
pub(crate) fn require_fresh_output_path(control: &Path, root: &Path) -> Result<(), String> {
    if retired::read(control, root)?.is_some() {
        return Err(format!(
            "{} is a retired output path; run `oxide outputs adopt` to choose a fresh root",
            root.display()
        ));
    }
    Ok(())
}

pub(crate) fn fresh_output(control: &Path, selected: &Selected) -> Result<barge::Root, String> {
    let area = output_area(control, selected)?;
    let root = area
        .create_root("outputs")
        .map_err(|error| error.to_string())?;
    area.pin(&root.id, "Oxide output transition")
        .map_err(|error| error.to_string())?;
    Ok(root)
}

fn record_import(control: &Path, root: &Path, id: &str) -> Result<(), String> {
    store::fence_output_writer(control)?;
    if fs::symlink_metadata(registry_path(control))
        .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
    {
        return Ok(());
    }
    let _registry = lock_registry(control)?;
    oxide_storage::lease::check_control_writer(control).map_err(|error| error.to_string())?;
    let Some(mut registry) = read_registry(control)? else {
        return Ok(());
    };
    let mut changed = false;
    for row in registry.rows.iter_mut().filter(|row| row.root == root) {
        if row.barge_id.as_deref() != Some(id) {
            row.barge_id = Some(id.to_owned());
            changed = true;
        }
    }
    if changed {
        registry.bump()?;
        write_registry(control, &registry)?;
    }
    Ok(())
}

#[cfg(test)]
mod plan_identity_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    struct Fixture {
        temp: crate::test_fixture::TempDir,
        store: Store,
        control: PathBuf,
        area: barge::Area,
        original: barge::Root,
        registry: Registry,
        plan: Preview,
    }

    fn fixture() -> Fixture {
        let fixture = crate::test_fixture::TempDir::new("oxide-prune-identity").unwrap();
        let store = Store::for_tests(&fixture.path().join("pool"));
        let control = store.owner_control().to_path_buf();
        seed_test_registry(&control).unwrap();
        let selected = Selected {
            kind: RootKind::Local,
            root: fixture.path().join("outputs/placeholder"),
            volume_uuid: None,
            nonce: None,
            generation: 1,
        };
        let area = output_area(&control, &selected).unwrap();
        let original = area.create_root("victim").unwrap();
        let mut registry = ready_registry(&control).unwrap();
        registry.rows.push(Row {
            checkout_id: "a".repeat(64),
            checkout: fixture.path().join("checkout"),
            checkout_volume_uuid: checkout_volume_uuid(fixture.path()),
            receipt: control.join("receipt.json"),
            member: "debug".to_owned(),
            root: original.path.clone(),
            root_kind: RootKind::Local,
            volume_uuid: None,
            nonce: None,
            generation: 1,
            root_dev: None,
            root_ino: None,
            marker_digest: None,
            selected: false,
            pending: false,
            pruned_ms: None,
            reservation: None,
            cancelling: None,
            barge_id: Some(original.id.clone()),
            recipe: "test".to_owned(),
        });
        // An older unmapped history row supplies no storage authority.
        let mut historical = registry.rows[0].clone();
        historical.member = "target".to_owned();
        historical.barge_id = None;
        registry.rows.push(historical);
        write_registry(&control, &registry).unwrap();
        let plan = expiry::preview(
            &control,
            &registry,
            expiry::Policy::current(7),
            &expiry::Pass::until(Instant::now() + SNAPSHOT_TIME),
        );
        assert_eq!(plan.roots.len(), 1);
        assert_eq!(plan.roots[0].id, original.id);
        assert_eq!(plan.roots[0].area, "oxide/outputs");
        Fixture {
            temp: fixture,
            store,
            control,
            area,
            original,
            registry,
            plan,
        }
    }

    fn receipt_for(fixture: &Fixture, state: &str, selected: Option<&Selected>) -> Receipt {
        let links = selected.map_or_else(Vec::new, |selected| {
            vec![serde_json::json!({"member": "debug", "selected": selected})]
        });
        serde_json::from_value(serde_json::json!({
            "version": "oxide.outputs.transition/3", "checkout": fixture.registry.rows[0].checkout,
            "checkout_id": fixture.registry.rows[0].checkout_id, "generation": 1,
            "state": state, "layout": "profile", "links": links, "updated_ms": 0
        }))
        .unwrap()
    }

    #[test]
    fn pinning_uses_the_updated_registry_not_its_stale_disk_preimage() {
        let fixture = fixture();
        let selected = Selected {
            kind: RootKind::Local,
            root: fixture.original.path.clone(),
            volume_uuid: None,
            nonce: None,
            generation: 1,
        };
        let receipt = receipt_for(&fixture, "committed", Some(&selected));
        let mut stale = fixture.registry.clone();
        stale.rows[0].pruned_ms = Some(1);
        write_registry(&fixture.control, &stale).unwrap();
        pin_references(&fixture.control, &receipt, &fixture.registry).unwrap();
        assert!(pin_record_exists(&fixture.original.path, &fixture.original.id).unwrap());
    }

    #[test]
    fn finishing_a_receipt_keeps_absent_historical_roots_without_failing() {
        let fixture = fixture();
        let receipt = receipt_for(&fixture, "detached", None);
        // The already-unpinned historical root is harmless on repeated finish.
        finish_receipt(&fixture.control, &receipt).unwrap();
        let mut registry = fixture.registry.clone();
        registry.rows[0].root = fixture.temp.path().join("absent-drive/outputs/gone");
        registry.rows.truncate(1);
        write_registry(&fixture.control, &registry).unwrap();
        finish_receipt(&fixture.control, &receipt).unwrap();
        assert!(!registry.rows[0].root.exists());
    }

    #[test]
    fn registry_write_does_not_truncate_a_preexisting_temp() {
        let fixture = fixture();
        let temp =
            registry_dir(&fixture.control).join(format!(".registry.tmp-{}", std::process::id()));
        fs::write(&temp, b"keep").unwrap();
        write_registry(&fixture.control, &fixture.registry).unwrap();
        assert_eq!(fs::read(temp).unwrap(), b"keep");
    }

    /// An application that begins with no time left still settles one planned
    /// root. Without that guarantee a slow absent-root scan could cut every pass
    /// at zero and automatic expiry would never free anything.
    #[test]
    fn a_spent_apply_deadline_still_attempts_one_planned_root() {
        let Fixture {
            temp: _temp,
            store,
            control: _control,
            area,
            original,
            registry,
            plan,
        } = fixture();
        let spent = Instant::now();
        let applied = apply_plan(
            &store,
            &registry,
            &plan,
            expiry::Policy::current(7),
            spent,
            false,
        )
        .unwrap();
        assert_eq!(
            applied.last,
            Some(RootKey::of_root(&original.path, &original.id)),
            "the first planned root is still attempted"
        );
        assert!(
            !applied.cut,
            "the plan's only root was attempted, so nothing was deferred"
        );
        assert!(!original.path.exists(), "the attempted root was freed");
        assert!(area.resolve(&original.id).is_err());
    }

    #[test]
    fn registry_write_failure_after_eviction_is_a_failed_execution() {
        let Fixture {
            temp: _temp,
            store,
            control,
            area,
            original,
            registry,
            plan,
        } = fixture();
        let path = registry_path(&control);
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        fs::write(path.join("block-publication"), b"keep").unwrap();
        let error = apply_plan(
            &store,
            &registry,
            &plan,
            expiry::Policy::current(7),
            Instant::now() + SNAPSHOT_TIME,
            false,
        )
        .unwrap_err();
        assert!(error.contains("Barge moved 1 output root"), "{error}");
        assert!(error.contains("could not be published"), "{error}");
        assert!(!original.path.exists());
        assert!(area.resolve(&original.id).is_err());
        assert_eq!(fs::read(path.join("block-publication")).unwrap(), b"keep");
    }

    #[test]
    fn replacing_a_root_at_the_planned_path_never_deletes_the_replacement() {
        let Fixture {
            temp: _temp,
            store,
            control,
            area,
            original,
            registry,
            plan,
        } = fixture();
        let revision = registry.revision;
        area.evict(&original.id).unwrap();
        fs::create_dir(&original.path).unwrap();
        let folder = original.path.file_name().unwrap().to_str().unwrap();
        let replacement = area
            .adopt_root(folder, "replacement", "replacement-id")
            .unwrap();
        fs::write(replacement.path.join("keep"), b"replacement bytes").unwrap();
        assert!(evict_indexed(&store, &registry, &plan.roots[0]).is_err());
        assert_eq!(registry.revision, revision);
        assert_eq!(
            fs::read(replacement.path.join("keep")).unwrap(),
            b"replacement bytes"
        );
        assert_eq!(
            expiry::preview(
                &control,
                &registry,
                expiry::Policy::current(7),
                &expiry::Pass::until(Instant::now() + SNAPSHOT_TIME)
            )
            .roots,
            []
        );
    }

    /// Restore owner write access under `path` so a fixture can be removed
    /// after a test deliberately made a tree undeletable.
    #[cfg(target_os = "macos")]
    fn make_writable(path: &Path) {
        if fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir()) {
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
            for entry in fs::read_dir(path).unwrap() {
                make_writable(&entry.unwrap().path());
            }
        }
    }

    /// Barge moves the root out of its path before a deletion can fail. The
    /// registry must settle that root like any eviction, and the plan must not
    /// count the still-present trash copy as freed.
    #[test]
    fn a_root_moved_to_trash_is_settled_and_not_counted_as_freed() {
        #[cfg(not(target_os = "macos"))]
        {
            eprintln!("skipped: UF_IMMUTABLE PostCommit coverage requires macOS");
        }

        #[cfg(target_os = "macos")]
        {
            use std::ffi::CString;
            use std::os::unix::ffi::OsStrExt;

            #[allow(unsafe_code, reason = "Calls libc chflags")]
            fn set_immutable(path: &Path, immutable: bool) -> std::io::Result<()> {
                let path = CString::new(path.as_os_str().as_bytes()).map_err(|error| {
                    std::io::Error::new(std::io::ErrorKind::InvalidInput, error)
                })?;
                let flags = if immutable { libc::UF_IMMUTABLE } else { 0 };
                // SAFETY: `path` is a valid NUL-terminated pathname for the duration of the call.
                if unsafe { libc::chflags(path.as_ptr(), flags) } == 0 {
                    Ok(())
                } else {
                    Err(std::io::Error::last_os_error())
                }
            }

            // Root can clear a user immutable flag during deletion, so it cannot force this failure.
            if crate::process::effective_uid() == 0 {
                eprintln!("skipped: root can clear UF_IMMUTABLE during trash deletion");
                return;
            }
            let Fixture {
                temp,
                store,
                control,
                area,
                original,
                registry,
                plan,
            } = fixture();
            let protected = original.path.join("protected");
            fs::create_dir(&protected).unwrap();
            let file = protected.join("file");
            fs::write(&file, b"immutable until the test clears its flag").unwrap();
            set_immutable(&file, true).expect("set UF_IMMUTABLE on the fixture file");
            fs::set_permissions(&protected, fs::Permissions::from_mode(0o500)).unwrap();

            let not_freed = apply_plan(
                &store,
                &registry,
                &plan,
                expiry::Policy::current(7),
                Instant::now() + SNAPSHOT_TIME,
                false,
            )
            .unwrap()
            .not_freed;
            let retained_path = if original.path.exists() {
                original.path.clone()
            } else {
                fs::read_dir(original.path.parent().unwrap().join(".trash"))
                    .unwrap()
                    .next()
                    .expect("failed deletion leaves the renamed root in trash")
                    .unwrap()
                    .path()
            };
            set_immutable(&retained_path.join("protected/file"), false)
                .expect("clear UF_IMMUTABLE before fixture cleanup");

            assert_eq!(not_freed, 1);
            assert!(!original.path.exists());
            assert!(area.resolve(&original.id).is_err());
            assert!(ready_registry(&control)
                .unwrap()
                .rows
                .iter()
                .all(|row| row.root != original.path));
            make_writable(temp.path());
        }
    }

    /// A root Barge keeps (here: held) is not freed, and the plan says so.
    #[test]
    fn a_kept_root_is_counted_as_not_freed() {
        let Fixture {
            temp: _temp,
            store,
            control,
            area,
            original,
            registry,
            plan,
        } = fixture();
        let _hold = area
            .try_hold(&original.id, barge::Mode::Shared)
            .unwrap()
            .expect("the root is free to hold");

        let not_freed = apply_plan(
            &store,
            &registry,
            &plan,
            expiry::Policy::current(7),
            Instant::now() + SNAPSHOT_TIME,
            false,
        )
        .unwrap()
        .not_freed;

        assert_eq!(not_freed, 1);
        assert!(original.path.is_dir());
        let row = ready_registry(&control)
            .unwrap()
            .rows
            .into_iter()
            .find(|row| row.root == original.path)
            .unwrap();
        assert!(row.pruned_ms.is_none());
    }

    #[test]
    fn historical_intents_or_cancelled_overflow_refuse_safely() {
        let Fixture {
            temp: _temp,
            control,
            mut registry,
            ..
        } = fixture();
        // Empty `intents` and `cancelled_overflow` deserialize cleanly for existing registries.
        let mut doc = serde_json::to_value(&registry).unwrap();
        doc["intents"] = serde_json::json!([]);
        doc["cancelled_overflow"] = serde_json::json!([]);
        fs::write(registry_path(&control), serde_json::to_vec(&doc).unwrap()).unwrap();
        assert!(read_registry(&control).unwrap().is_some());

        // Non-empty `intents` refuses safely.
        registry.intents = vec![serde_json::json!({"id": "legacy-intent"})];
        fs::write(
            registry_path(&control),
            serde_json::to_vec(&registry).unwrap(),
        )
        .unwrap();
        let err = read_registry(&control).unwrap_err();
        assert!(err.contains("historical prune intents"), "{err}");

        // Non-empty `cancelled_overflow` refuses safely on deserialize.
        doc["intents"] = serde_json::json!([]);
        doc["cancelled_overflow"] = serde_json::json!(["checkout/tx"]);
        fs::write(registry_path(&control), serde_json::to_vec(&doc).unwrap()).unwrap();
        let err = read_registry(&control).unwrap_err();
        assert!(err.contains("overflow cancellations"), "{err}");
    }

    #[test]
    fn malformed_invocations_fail_before_any_store_is_touched() {
        for words in [
            vec!["prune"],
            vec!["prune", "--plan", "plan.json"],
            vec!["resolve-intent", "0123"],
        ] {
            let error = parse_command(&words).err().unwrap();
            assert_eq!(error, USAGE);
        }
        assert!(matches!(
            parse_command(&["prune", "--dry-run"]),
            Ok(Command::DryRun)
        ));
        assert!(!USAGE.contains("resolve-intent"));
    }

    /// Importing an unrecorded root reads the inventory that identifies it,
    /// and that read reports whether a pin already protects the root. A pinned
    /// root is reported as such, so its pin write is skipped; an unpinned root
    /// is not, so it is pinned.
    #[test]
    fn import_reports_the_pin_its_inventory_already_shows() {
        let Fixture {
            temp,
            control,
            area,
            ..
        } = fixture();
        let pinned = area.create_root("already-pinned").unwrap();
        area.pin(&pinned.id, "earlier pin").unwrap();
        let plain = area.create_root("unpinned").unwrap();
        let checkout = temp.path().join("checkout");
        let checkout_id = "a".repeat(64);
        let import = |root: &barge::Root| {
            let selected = Selected {
                kind: RootKind::Local,
                root: root.path.clone(),
                volume_uuid: None,
                nonce: None,
                generation: 1,
            };
            import_output(&control, None, &checkout, &checkout_id, &selected).unwrap()
        };

        let already = import(&pinned);
        assert_eq!(already.id, pinned.id);
        assert!(already.pinned);
        let fresh = import(&plain);
        assert_eq!(fresh.id, plain.id);
        assert!(!fresh.pinned);
    }

    /// The pin-record reader follows Barge's own pin and unpin. If Barge moves
    /// its record, this fails before a skip could trust a stale answer.
    #[test]
    fn the_pin_record_reader_agrees_with_barge_pins() {
        let Fixture {
            temp: _temp, area, ..
        } = fixture();
        let root = area.create_root("reader").unwrap();
        assert!(!pin_record_exists(&root.path, &root.id).unwrap());
        area.pin(&root.id, "reader pin").unwrap();
        assert!(pin_record_exists(&root.path, &root.id).unwrap());
        area.unpin(&root.id).unwrap();
        assert!(!pin_record_exists(&root.path, &root.id).unwrap());
    }

    /// Only `NotFound` reads as unpinned. Any other inspection error fails
    /// closed so `pin_selected` never skips `area.pin(...)` on an unknown state.
    #[test]
    fn the_pin_record_reader_fails_closed_on_non_not_found_errors() {
        let temp = crate::test_fixture::TempDir::new("oxide-pin-reader-errors").unwrap();
        let absent = temp.path().join("absent").join("root");
        assert!(!pin_record_exists(&absent, "any-id").unwrap());
        // A regular file in the parent position makes the record path fail
        // with NotADirectory, which is not NotFound.
        let file = temp.path().join("file");
        fs::write(&file, b"not a folder").unwrap();
        assert!(pin_record_exists(&file.join("root"), "any-id").is_err());

        // End-to-end: a recorded root whose pin-record directory is unreadable
        // fails closed in `import_output` rather than returning `pinned: true`
        // and silently skipping `area.pin(...)`.
        let Fixture {
            temp,
            control,
            original,
            registry,
            ..
        } = fixture();
        let checkout = temp.path().join("checkout");
        let checkout_id = "a".repeat(64);
        let selected = Selected {
            kind: RootKind::Local,
            root: original.path.clone(),
            volume_uuid: None,
            nonce: None,
            generation: 1,
        };
        let pins_dir = original.path.parent().unwrap().join(".barge").join("pins");
        fs::remove_dir_all(&pins_dir).unwrap();
        fs::write(&pins_dir, b"not a directory").unwrap();
        assert!(import_output(
            &control,
            Some(&registry),
            &checkout,
            &checkout_id,
            &selected,
        )
        .is_err());
    }

    #[test]
    fn record_import_serializes_with_publication_guard() {
        let Fixture {
            temp,
            control,
            original,
            ..
        } = fixture();
        let guard = store::publication_guard(&control).unwrap();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let control_clone = control.clone();
        let root_path = original.path.clone();
        let handle = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            record_import(&control_clone, &root_path, "recorded-id").unwrap();
        });
        started_rx.recv().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(50));
        let mut registry = ready_registry(&control).unwrap();
        let mut extra = registry.rows[0].clone();
        extra.checkout_id = "b".repeat(64);
        extra.member = "release".to_owned();
        extra.root = temp.path().join("outputs/other-root");
        registry.rows.push(extra.clone());
        registry.bump().unwrap();
        write_registry(&control, &registry).unwrap();
        drop(guard);

        handle.join().unwrap();
        let updated = ready_registry(&control).unwrap();
        assert!(
            updated
                .rows
                .iter()
                .any(|row| row.checkout_id == extra.checkout_id && row.root == extra.root),
            "concurrent registry update was clobbered by record_import"
        );
        assert!(
            updated
                .rows
                .iter()
                .filter(|row| row.root == original.path)
                .all(|row| row.barge_id.as_deref() == Some("recorded-id")),
            "record_import did not record barge_id"
        );
    }

    #[test]
    fn ensure_private_dir_creates_owner_only_and_rejects_broad_permissions() {
        let temp = crate::test_fixture::TempDir::new("oxide-private-dir").unwrap();
        let dir = temp.path().join("private");
        ensure_private_dir(&dir).unwrap();
        let mode = fs::symlink_metadata(&dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
        ensure_private_dir(&dir).unwrap();

        let broad = temp.path().join("broad");
        fs::create_dir(&broad).unwrap();
        fs::set_permissions(&broad, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(ensure_private_dir(&broad).is_err());
    }

    /// A recorded root reads no inventory, so its pin state must come from its
    /// pin record: an existing pin is skipped, and an unpinned root is pinned.
    #[test]
    fn a_recorded_import_reports_the_pin_its_record_shows() {
        let Fixture {
            temp,
            control,
            area,
            original,
            registry,
            ..
        } = fixture();
        let checkout = temp.path().join("checkout");
        let checkout_id = "a".repeat(64);
        let selected = Selected {
            kind: RootKind::Local,
            root: original.path.clone(),
            volume_uuid: None,
            nonce: None,
            generation: 1,
        };
        let import = || {
            import_output(
                &control,
                Some(&registry),
                &checkout,
                &checkout_id,
                &selected,
            )
            .unwrap()
        };

        assert!(!import().pinned);
        area.pin(&original.id, "recorded pin").unwrap();
        let recorded = import();
        assert_eq!(recorded.id, original.id);
        assert!(recorded.pinned);
        area.unpin(&original.id).unwrap();
        assert!(!import().pinned);
    }
}

#[cfg(test)]
mod output_area_tests {
    use super::*;
    use crate::removable::{DriveMode, Registration, REGISTRATION_VERSION};
    use std::os::unix::fs::DirBuilderExt;

    /// Write the registration `register-removable` keeps in the internal
    /// control directory, with the given outputs directory.
    fn register(control: &Path, mount: &Path, outputs_dir: &str) {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(control)
            .unwrap();
        let registration = Registration {
            version: REGISTRATION_VERSION,
            mount_point: mount.to_path_buf(),
            volume_uuid: "A6AC3ED7-33EA-46B4-8082-7254CF291ED2".to_owned(),
            container_uuid: "A6AC3ED7-33EA-46B4-8082-7254CF291ED2".to_owned(),
            reserve_bytes: 1 << 20,
            cap_bytes: 1 << 20,
            quota_bytes: None,
            capacity_bytes: None,
            registered_ms: 1,
            mode: DriveMode::Permanent,
            payload_dir: "builds/oxide/pool".to_owned(),
            outputs_dir: outputs_dir.to_owned(),
        };
        crate::removable::write_registration(control, &registration).unwrap();
    }

    fn external(root: PathBuf) -> Selected {
        Selected {
            kind: RootKind::External,
            root,
            volume_uuid: Some("A6AC3ED7-33EA-46B4-8082-7254CF291ED2".to_owned()),
            nonce: None,
            generation: 1,
        }
    }

    #[test]
    fn nested_registered_outputs_take_the_registration_mount_and_folder() {
        let temp = crate::test_fixture::TempDir::new("oxide-output-area-nested").unwrap();
        let control = temp.path().join("control");
        let mount = temp.path().join("drive");
        register(&control, &mount, "builds/oxide/outputs");
        let selected = external(mount.join("builds/oxide/outputs/app-0000"));
        let parent = selected.root().parent().unwrap().to_path_buf();
        let (found_mount, folder) =
            output_area_location(&control, &selected, &parent, Registered::Fresh).unwrap();
        assert_eq!(found_mount, mount);
        assert_eq!(folder, "builds/oxide/outputs");
    }

    #[test]
    fn default_external_root_keeps_the_single_oxide_outputs_folder() {
        let temp = crate::test_fixture::TempDir::new("oxide-output-area-default").unwrap();
        let control = temp.path().join("control");
        let mount = temp.path().join("drive");
        let selected = external(mount.join("oxide-outputs/app-0000"));
        let parent = selected.root().parent().unwrap().to_path_buf();
        let (found_mount, folder) =
            output_area_location(&control, &selected, &parent, Registered::Fresh).unwrap();
        assert_eq!(found_mount, mount);
        assert_eq!(folder, "oxide-outputs");
    }

    #[test]
    fn nested_external_root_outside_the_registration_refuses() {
        let temp = crate::test_fixture::TempDir::new("oxide-output-area-refuse").unwrap();
        let control = temp.path().join("control");
        let mount = temp.path().join("drive");
        register(&control, &mount, "builds/oxide/outputs");
        let selected = external(mount.join("elsewhere/nested/app-0000"));
        let parent = selected.root().parent().unwrap().to_path_buf();
        let error =
            output_area_location(&control, &selected, &parent, Registered::Fresh).unwrap_err();
        assert!(error.contains("registered outputs directory"), "{error}");
    }
}

#[cfg(test)]
mod remount_identity_tests {
    use super::names_same_root;
    use std::cell::Cell;

    const VOLUME: &str = "A6AC3ED7-33EA-46B4-8082-7254CF291ED2";
    const OTHER: &str = "11111111-2222-3333-4444-555555555555";
    /// The device the volume answered to before it was remounted.
    const EARLIER: u64 = 16_777_244;
    /// The device after the remount.
    const CURRENT: u64 = 16_777_240;

    #[test]
    fn the_same_volume_and_inode_on_a_new_device_name_the_same_root() {
        assert!(names_same_root(
            Some(EARLIER),
            Some(42),
            Some(VOLUME),
            CURRENT,
            42,
            || Some(VOLUME.to_owned())
        ));
    }

    #[test]
    fn the_same_inode_on_a_different_volume_is_refused() {
        assert!(!names_same_root(
            Some(EARLIER),
            Some(42),
            Some(VOLUME),
            CURRENT,
            42,
            || Some(OTHER.to_owned())
        ));
    }

    #[test]
    fn the_same_inode_on_an_unknown_volume_is_refused() {
        assert!(!names_same_root(
            Some(EARLIER),
            Some(42),
            Some(VOLUME),
            CURRENT,
            42,
            || None
        ));
    }

    #[test]
    fn a_different_inode_on_a_new_device_is_refused() {
        assert!(!names_same_root(
            Some(EARLIER),
            Some(42),
            Some(VOLUME),
            CURRENT,
            43,
            || Some(VOLUME.to_owned())
        ));
    }

    #[test]
    fn a_different_inode_on_the_same_device_is_refused() {
        assert!(!names_same_root(
            Some(EARLIER),
            Some(42),
            Some(VOLUME),
            EARLIER,
            43,
            || Some(VOLUME.to_owned())
        ));
    }

    #[test]
    fn the_same_device_needs_no_volume_read() {
        let read = Cell::new(false);
        assert!(names_same_root(
            Some(EARLIER),
            Some(42),
            Some(VOLUME),
            EARLIER,
            42,
            || {
                read.set(true);
                None
            }
        ));
        assert!(!read.get());
    }

    #[test]
    fn volume_uuids_compare_without_regard_to_case() {
        assert!(names_same_root(
            Some(EARLIER),
            Some(42),
            Some(VOLUME),
            CURRENT,
            42,
            || Some(VOLUME.to_ascii_lowercase())
        ));
    }

    #[test]
    fn a_remount_without_a_recorded_inode_is_refused() {
        assert!(!names_same_root(
            Some(EARLIER),
            None,
            Some(VOLUME),
            CURRENT,
            42,
            || Some(VOLUME.to_owned())
        ));
    }

    #[test]
    fn a_root_without_a_recorded_volume_keeps_its_device() {
        // Checkout-local roots record no volume UUID, so a changed device refuses.
        assert!(!names_same_root(
            Some(EARLIER),
            Some(42),
            None,
            CURRENT,
            42,
            || Some(VOLUME.to_owned())
        ));
    }

    #[test]
    fn an_unrecorded_device_does_not_constrain_the_root() {
        assert!(names_same_root(None, Some(42), None, CURRENT, 42, || None));
    }
}
