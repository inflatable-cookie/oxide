//! Removable build volume, part 1: registration, selection when a build
//! starts, and status. Flush before a slot goes idle lives in the store.
//!
//! Owning contract: `docs/knowledge/contracts/workflow.md` (Removable build
//! volume). The registration, the removable pool's config, ledger, lock and
//! Oxide state all stay in the internal pool's control directory; only slot
//! payload lives on the volume, under [`PAYLOAD_DIR`]. Identity comes from
//! the kernel ([`Binding`]) and, at registration (and `describe
//! --verify-container`) only, from `diskutil` (`diskutil info -plist`,
//! `diskutil apfs list -plist <container>`) for the container UUID, APFS
//! roles and quota.

use crate::config::{self, Facts};
use crate::process;
use crate::store::{self, Backend, Store};
use crate::MIB;
use barge::Os;
use oxide_storage::lease::managed::init_volume_pool;
use oxide_storage::storage::{AreaConfig, Storage};
use oxide_storage::volume::{self, Binding};
use serde::{Deserialize, Serialize};
use std::ffi::{CString, OsString};
use std::fs::{self, File};
use std::io::{ErrorKind, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Registration file in the internal control directory.
pub(crate) const REGISTRATION: &str = "removable.json";
/// The removable pool's internal root (config, ledger, lock, Oxide state).
pub const POOL_DIR: &str = "removable";
/// The payload directory directly under the volume's mount root: the default
/// for a registration, which records its own relative path (oxide#362).
pub const PAYLOAD_DIR: &str = "oxide-pool";
const LEGACY_REGISTRATION_VERSION: u32 = 1;
const V2_REGISTRATION_VERSION: u32 = 2;
pub(crate) const REGISTRATION_VERSION: u32 = 3;
pub(crate) const MAX_REGISTRATION_BYTES: u64 = 16 * 1024;
pub const MAX_PLIST_BYTES: usize = 4 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DriveMode {
    Ephemeral,
    Permanent,
}

impl DriveMode {
    fn parse(value: &str) -> Result<Self, String> {
        match value {
            "ephemeral" => Ok(Self::Ephemeral),
            "permanent" => Ok(Self::Permanent),
            _ => Err(format!(
                "unknown drive mode {value:?}; use ephemeral or permanent"
            )),
        }
    }
}

impl std::fmt::Display for DriveMode {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Ephemeral => "ephemeral",
            Self::Permanent => "permanent",
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Registration {
    pub version: u32,
    pub mount_point: PathBuf,
    pub volume_uuid: String,
    pub container_uuid: String,
    /// Free space below which Barge prunes idle roots to make room. It is a
    /// prune trigger, never a selection refusal; the floor refuses admission.
    /// Chosen by the operator; Oxide never picks it.
    pub reserve_bytes: u64,
    /// Oxide's admission budget on the volume. Not an APFS quota.
    pub cap_bytes: u64,
    /// The volume's APFS quota at registration; `None` when it has none.
    pub quota_bytes: Option<u64>,
    /// The volume's physical capacity at registration, shared with every
    /// other directory on it.
    pub capacity_bytes: Option<u64>,
    pub registered_ms: u64,
    pub mode: DriveMode,
    /// The payload directory under the volume root: a clean relative path of
    /// at most [`volume::MAX_RELATIVE_DEPTH`] names, never nested in or equal
    /// to `outputs_dir`.
    pub payload_dir: String,
    /// The output roots directory under the volume root, same shape rules.
    pub outputs_dir: String,
}

impl Registration {
    /// The payload directory under the volume root.
    pub fn payload_dir(&self) -> &str {
        &self.payload_dir
    }

    /// The output roots directory under the volume root.
    pub fn outputs_dir(&self) -> &str {
        &self.outputs_dir
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyRegistration {
    version: u32,
    mount_point: PathBuf,
    volume_uuid: String,
    container_uuid: String,
    reserve_bytes: u64,
    cap_bytes: u64,
    quota_bytes: Option<u64>,
    capacity_bytes: Option<u64>,
    registered_ms: u64,
}

impl From<LegacyRegistration> for Registration {
    fn from(registration: LegacyRegistration) -> Self {
        Self {
            version: registration.version,
            mount_point: registration.mount_point,
            volume_uuid: registration.volume_uuid,
            container_uuid: registration.container_uuid,
            reserve_bytes: registration.reserve_bytes,
            cap_bytes: registration.cap_bytes,
            quota_bytes: registration.quota_bytes,
            capacity_bytes: registration.capacity_bytes,
            registered_ms: registration.registered_ms,
            mode: DriveMode::Ephemeral,
            payload_dir: PAYLOAD_DIR.to_owned(),
            outputs_dir: crate::outputs::EXTERNAL_DIR.to_owned(),
        }
    }
}

/// Version 2: the version 3 fields without the directory layout, which reads
/// as the defaults.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct V2Registration {
    version: u32,
    mount_point: PathBuf,
    volume_uuid: String,
    container_uuid: String,
    reserve_bytes: u64,
    cap_bytes: u64,
    quota_bytes: Option<u64>,
    capacity_bytes: Option<u64>,
    registered_ms: u64,
    mode: DriveMode,
}

impl From<V2Registration> for Registration {
    fn from(registration: V2Registration) -> Self {
        Self {
            version: registration.version,
            mount_point: registration.mount_point,
            volume_uuid: registration.volume_uuid,
            container_uuid: registration.container_uuid,
            reserve_bytes: registration.reserve_bytes,
            cap_bytes: registration.cap_bytes,
            quota_bytes: registration.quota_bytes,
            capacity_bytes: registration.capacity_bytes,
            registered_ms: registration.registered_ms,
            mode: registration.mode,
            payload_dir: PAYLOAD_DIR.to_owned(),
            outputs_dir: crate::outputs::EXTERNAL_DIR.to_owned(),
        }
    }
}

/// Only the version is read before the strict shape of that version.
#[derive(Deserialize)]
struct VersionProbe {
    version: u32,
}

/// Which pool a build uses, and why.
pub struct Selected {
    pub store: Store,
    /// `None` when nothing is registered: the internal pool, unchanged.
    pub note: Option<String>,
    pub removable: bool,
    pub mode: Option<DriveMode>,
    /// The reason this command selected the internal pool, from the same
    /// registration snapshot as `mode`.
    pub fallback_reason: Option<String>,
    /// The registration this command selected the removable pool under, the
    /// snapshot its `store` was opened for. `None` unless `removable`.
    pub registration: Option<Registration>,
}

const USAGE: &str = "\
usage: oxide pool register-removable <mount-point> --reserve <size> --cap <size> [--mode ephemeral|permanent] [--payload-dir <rel>] [--outputs-dir <rel>]
       oxide pool set-mode <ephemeral|permanent>
       oxide pool recover-interrupted <slot>
       oxide pool describe --json [--verify-container]

register-removable registers a dedicated APFS volume mounted directly under
/Volumes as the preferred build pool. The default mode is ephemeral. <size> is bytes or a whole number of
KB, MB, GB, TB, KiB, MiB, GiB or TiB. --reserve is the free space Barge keeps
on the volume: below it, admission prunes idle roots to make room, and the
floor refuses admission only when that space cannot be recovered. --cap is
Oxide's admission budget on the volume. Both are required.

--payload-dir and --outputs-dir name the pool's payload and the output roots
directories under the volume root, as clean relative paths of up to 8 names
(for example builds/oxide/pool and builds/oxide/outputs). The defaults are
oxide-pool and oxide-outputs. They must differ and neither may contain the
other.

set-mode updates the existing removable registration only. Permanent mode
warns when a build falls back to the internal pool; ephemeral mode keeps the
existing fallback diagnostic.

recover-interrupted releases a slot `oxide status` shows held by an
interrupted command whose Cargo group was not recorded or whose lease is not
provably its own. Run it only when nothing still writes in that slot.

describe --json prints the registered drive as stable, read-only JSON on
stdout (schema oxide.pool.describe/1). It changes nothing. Its checks are the
kernel binding a build's selection makes, so it does not run diskutil.
--verify-container adds the diskutil APFS container and role recheck that
registration makes, at roughly a quarter of a second per call.";

/// `oxide pool ...`
pub fn run(args: &[OsString]) -> Result<u8, String> {
    let args: Vec<&str> = args
        .iter()
        .map(|arg| arg.to_str().ok_or("arguments must be valid UTF-8"))
        .collect::<Result<_, _>>()?;
    match args.as_slice() {
        ["describe", rest @ ..] => {
            let mut verify_container = false;
            let mut json = false;
            for arg in rest {
                match *arg {
                    "--json" => json = true,
                    "--verify-container" => verify_container = true,
                    other => return Err(format!("unknown option {other}\n{USAGE}")),
                }
            }
            if !json {
                return Err(USAGE.to_owned());
            }
            crate::describe::print_json(verify_container)
        }
        ["register-removable", rest @ ..] => {
            let mut mount = None;
            let mut reserve = None;
            let mut cap = None;
            let mut mode = None;
            let mut payload_dir = None;
            let mut outputs_dir = None;
            let mut rest = rest.iter();
            while let Some(arg) = rest.next() {
                match *arg {
                    "--reserve" => reserve = Some(*rest.next().ok_or("--reserve needs a size")?),
                    "--cap" => cap = Some(*rest.next().ok_or("--cap needs a size")?),
                    "--payload-dir" => {
                        payload_dir =
                            Some(*rest.next().ok_or("--payload-dir needs a relative path")?);
                    }
                    "--outputs-dir" => {
                        outputs_dir =
                            Some(*rest.next().ok_or("--outputs-dir needs a relative path")?);
                    }
                    "--mode" => {
                        mode = Some(DriveMode::parse(
                            rest.next().ok_or("--mode needs ephemeral or permanent")?,
                        )?);
                    }
                    other if other.starts_with('-') => {
                        return Err(format!("unknown option {other}\n{USAGE}"))
                    }
                    other if mount.is_none() => mount = Some(other),
                    _ => return Err(USAGE.to_owned()),
                }
            }
            let (Some(mount), Some(reserve), Some(cap)) = (mount, reserve, cap) else {
                return Err(USAGE.to_owned());
            };
            let reserve = size("--reserve", reserve)?;
            let cap = size("--cap", cap)?;
            let payload_dir = payload_dir.unwrap_or(PAYLOAD_DIR);
            let outputs_dir = outputs_dir.unwrap_or(crate::outputs::EXTERNAL_DIR);
            validate_layout_paths(payload_dir, outputs_dir)?;
            register(
                Path::new(mount),
                reserve,
                cap,
                mode.unwrap_or(DriveMode::Ephemeral),
                payload_dir,
                outputs_dir,
            )
        }
        ["set-mode", mode] => set_mode(DriveMode::parse(mode)?),
        ["recover-interrupted", slot] => {
            let Some(internal) = Store::open_existing()? else {
                return Err("no pool exists".to_owned());
            };
            let target = match registration(&internal)? {
                Some(registration) if !internal_holds(&internal, slot)? => Store::open_removable(
                    &internal.control().join(POOL_DIR),
                    registration.mount_point.join(registration.payload_dir()),
                    internal.max_active(),
                )?,
                _ => internal,
            };
            target.recover_interrupted(slot)?;
            println!("released slot {slot} in {}", target.pool.display());
            Ok(0)
        }
        _ => Err(USAGE.to_owned()),
    }
}

fn size(flag: &str, value: &str) -> Result<u64, String> {
    store::parse_cap(value, Backend::ApfsVolume)
        .map_err(|error| error.replace("OXIDE_POOL_CAP", flag))
}

fn register(
    mount: &Path,
    reserve: u64,
    cap: u64,
    mode: DriveMode,
    payload_dir: &str,
    outputs_dir: &str,
) -> Result<u8, String> {
    if !cfg!(target_os = "macos") {
        return Err("the removable apfs-volume-v1 backend is macOS-only".to_owned());
    }
    // Every check before the first write. The mounted root's own ownership
    // and mode are part of that: a group- or other-writable drive root lets
    // another process redirect the pool's payload.
    let binding = Binding::open(mount, None)?;
    if !volume::writable(binding.mount_point())? {
        return Err(format!("{} is not writable", mount.display()));
    }
    let identity = disk_identity(binding.mount_point(), binding.uuid(), &plist)?;
    check_identity(&identity)?;
    let internal = Store::open_or_create()?;
    let control = internal.control().to_path_buf();
    let _admission = store::lock_admission(&control)?;
    store::publish_writer_generation(&control)?;
    if let Some(previous) = previous_registration(&internal) {
        return Err(previous_registration_refusal(&previous));
    }
    if read_registration(&control)?.is_some()
        || fs::symlink_metadata(control.join(POOL_DIR)).is_ok()
    {
        return Err(format!(
            "a removable pool is already registered for {}",
            internal.pool.display()
        ));
    }
    // Revalidate the root immediately before the first media write: the
    // registration is refused, not repaired, if it changed.
    let facts = binding.verify()?;
    let pool = control.join(POOL_DIR);
    let created = Created::note(binding.mount_point(), payload_dir);
    let established = init_volume_pool(&pool, &binding, payload_dir, cap)
        .map_err(|error| format!("cannot create the removable pool: {error}"))
        .and_then(|_| {
            let registration = Registration {
                version: REGISTRATION_VERSION,
                mount_point: binding.mount_point().to_path_buf(),
                volume_uuid: binding.uuid().to_owned(),
                container_uuid: identity.container_uuid,
                reserve_bytes: reserve,
                cap_bytes: cap,
                quota_bytes: identity.quota_bytes,
                capacity_bytes: facts.capacity_bytes,
                registered_ms: process::now_ms(),
                mode,
                payload_dir: payload_dir.to_owned(),
                outputs_dir: outputs_dir.to_owned(),
            };
            registered_area(&removable_control(&control), &registration)?;
            write_registration(&control, &registration)?;
            Ok(registration)
        });
    let registration = match established {
        Ok(registration) => registration,
        // The initializer does not report creation identities; preserve any
        // paths whose ownership by this attempt cannot be established.
        Err(error) => {
            return Err(roll_back_registration(
                &pool,
                binding.mount_point(),
                payload_dir,
                &created,
                error,
            ))
        }
    };
    println!(
        "registered removable pool on {} (volume {}, container {}): reserve {} MiB, admission cap {} MiB; payload {}, outputs {}",
        registration.mount_point.display(),
        registration.volume_uuid,
        registration.container_uuid,
        reserve / MIB,
        cap / MIB,
        registration.mount_point.join(payload_dir).display(),
        registration.mount_point.join(outputs_dir).display(),
    );
    Ok(0)
}

/// The volume folder that the registered area uses for its slots, under
/// [`PAYLOAD_DIR`].
const SLOTS_FOLDER: &str = "slots";

/// Which drive-side directories were absent before a registration attempt, so
/// a failed attempt removes only what it created.
struct Created {
    payload: bool,
    slots: bool,
}

impl Created {
    fn note(mount: &Path, payload_dir: &str) -> Self {
        let payload = mount.join(payload_dir);
        let absent = |path: &Path| {
            fs::symlink_metadata(path)
                .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
        };
        Self {
            payload: absent(&payload),
            slots: absent(&payload.join(SLOTS_FOLDER)),
        }
    }
}

/// Preserve paths whose creation by this attempt cannot be established.
/// Return the original error with the retained paths for inspection.
fn roll_back_registration(
    pool: &Path,
    mount: &Path,
    payload_dir: &str,
    created: &Created,
    error: String,
) -> String {
    // The initializer does not report which mkdir operations it performed or
    // bind their identities to us. Absence observed before it ran is not proof
    // that an entry now at that path belongs to this attempt.
    // A nested payload directory may leave each intermediate parent behind
    // as well, so every prefix of it under the mount is reported.
    let mut candidates = vec![pool.to_path_buf()];
    let mut prefix = mount.to_path_buf();
    for component in payload_dir.split('/') {
        prefix.push(component);
        candidates.push(prefix.clone());
    }
    candidates.push(mount.join(payload_dir).join(SLOTS_FOLDER));
    let mut retained = Vec::new();
    for path in candidates {
        if fs::symlink_metadata(&path).is_ok() {
            retained.push(path.display().to_string());
        }
    }
    let _ = (created.payload, created.slots);
    if retained.is_empty() {
        error
    } else {
        format!(
            "{error}; registration left unverified paths untouched: {}",
            retained.join(", ")
        )
    }
}

fn set_mode(mode: DriveMode) -> Result<u8, String> {
    let Some(control) = Store::existing_control()? else {
        return Err("no pool exists".to_owned());
    };
    set_mode_in_control(&control, mode)?;
    println!("removable pool mode set to {mode}");
    Ok(0)
}

fn set_mode_in_control(control: &Path, mode: DriveMode) -> Result<(), String> {
    let _admission = store::lock_admission(control)?;
    store::publish_writer_generation(control)?;
    let mut registration =
        read_registration(control)?.ok_or_else(|| "no removable pool is registered".to_owned())?;
    registration.version = REGISTRATION_VERSION;
    registration.mode = mode;
    write_registration(control, &registration)
}

/// What `diskutil` reports about a mounted volume, as checked at
/// registration and, when `describe --verify-container` asks, again there.
pub struct DiskIdentity {
    pub container_uuid: String,
    container_ref: String,
    /// The container holding `/System/Volumes/Data`.
    data_container_ref: String,
    roles: Vec<String>,
    quota_bytes: Option<u64>,
}

/// `read` runs one `diskutil` query as JSON: the build path's [`plist`], or
/// `oxide pool describe`'s bounded reader.
pub fn disk_identity(
    mount: &Path,
    uuid: &str,
    read: &dyn Fn(&[&str]) -> Result<serde_json::Value, String>,
) -> Result<DiskIdentity, String> {
    let info = read(&["info", "-plist", path_str(mount)?])?;
    let field = |key: &str| info.get(key).and_then(serde_json::Value::as_str);
    if !field("VolumeUUID").is_some_and(|observed| observed.eq_ignore_ascii_case(uuid)) {
        return Err(format!(
            "diskutil reports volume {:?} at {}, not the kernel's {uuid}",
            field("VolumeUUID"),
            mount.display()
        ));
    }
    if field("MountPoint") != Some(path_str(mount)?) || field("FilesystemType") != Some("apfs") {
        return Err(format!(
            "diskutil does not report {} as a mounted APFS volume",
            mount.display()
        ));
    }
    let container_ref = field("APFSContainerReference")
        .ok_or_else(|| format!("diskutil reports no APFS container for {}", mount.display()))?
        .to_owned();
    let data = read(&["info", "-plist", "/System/Volumes/Data"])?;
    let data_container_ref = data
        .get("APFSContainerReference")
        .and_then(serde_json::Value::as_str)
        .ok_or("diskutil reports no container for /System/Volumes/Data")?
        .to_owned();
    let list = read(&["apfs", "list", "-plist", &container_ref])?;
    let entry = list["Containers"]
        .as_array()
        .and_then(|containers| containers.first())
        .ok_or("diskutil listed no container")?;
    let container_uuid = entry["APFSContainerUUID"]
        .as_str()
        .ok_or("diskutil reports no container UUID")?
        .to_owned();
    let volume = entry["Volumes"]
        .as_array()
        .and_then(|volumes| {
            volumes.iter().find(|volume| {
                volume["APFSVolumeUUID"]
                    .as_str()
                    .is_some_and(|observed| observed.eq_ignore_ascii_case(uuid))
            })
        })
        .ok_or("diskutil does not list the volume in its container")?;
    let roles = volume["Roles"]
        .as_array()
        .ok_or("diskutil reports no role list for the volume")?
        .iter()
        .map(|role| role.as_str().map(str::to_owned).ok_or("a role is not text"))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(DiskIdentity {
        container_uuid,
        container_ref,
        data_container_ref,
        roles,
        quota_bytes: volume["CapacityQuota"].as_u64().filter(|quota| *quota > 0),
    })
}

/// Registration, and `describe --verify-container`, check that the volume is
/// outside the boot/data container and has no refused APFS role. Selection
/// does not rerun this: the registered volume UUID pins the volume it selects.
pub fn check_identity(identity: &DiskIdentity) -> Result<(), String> {
    if identity.container_ref == identity.data_container_ref {
        return Err("the volume is in the internal boot/data container".to_owned());
    }
    let roles: Vec<&str> = identity.roles.iter().map(String::as_str).collect();
    refuse_roles(&roles)
}

/// Only a plain data volume with no APFS role is accepted: a Time Machine
/// Backup volume, the system, data, preboot, recovery, VM and every other
/// role refuse.
fn refuse_roles(roles: &[&str]) -> Result<(), String> {
    if roles.contains(&"Backup") {
        return Err("the volume has the APFS Backup (Time Machine) role".to_owned());
    }
    if !roles.is_empty() {
        return Err(format!(
            "the volume has APFS role {}; only a volume without a role is accepted",
            roles.join(", ")
        ));
    }
    Ok(())
}

/// `diskutil <args>` as JSON, via `plutil`. Bounded output.
fn plist(args: &[&str]) -> Result<serde_json::Value, String> {
    let mut diskutil = Command::new("/usr/sbin/diskutil");
    diskutil.args(args);
    let output = crate::budget::output(&mut diskutil)
        .map_err(|error| format!("cannot run diskutil: {error}"))?;
    if !output.status.success() || output.stdout.len() > MAX_PLIST_BYTES {
        return Err(format!(
            "diskutil {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let mut convert = Command::new("/usr/bin/plutil");
    convert.args(["-convert", "json", "-o", "-", "-"]);
    let json = crate::budget::output_with_stdin(&mut convert, output.stdout)
        .map_err(|error| format!("cannot run plutil: {error}"))?;
    if !json.status.success() || json.stdout.len() > MAX_PLIST_BYTES {
        return Err("plutil could not convert diskutil's output".to_owned());
    }
    serde_json::from_slice(&json.stdout).map_err(|error| format!("diskutil output: {error}"))
}

fn path_str(path: &Path) -> Result<&str, String> {
    path.to_str()
        .ok_or_else(|| "the mount point must be valid UTF-8".to_owned())
}

pub(crate) fn write_registration(
    control: &Path,
    registration: &Registration,
) -> Result<(), String> {
    let temp_name = format!(
        "{REGISTRATION}.tmp.{}.{}.{}",
        std::process::id(),
        process::now_ms(),
        std::sync::atomic::AtomicU64::fetch_add(
            &REGISTRATION_TEMP_SEQUENCE,
            1,
            std::sync::atomic::Ordering::Relaxed,
        )
    );
    write_registration_with_temp_name(control, registration, &temp_name)
}

static REGISTRATION_TEMP_SEQUENCE: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

#[allow(unsafe_code, reason = "Uses POSIX descriptor and file operations")]
fn write_registration_with_temp_name(
    control: &Path,
    registration: &Registration,
    temp_name: &str,
) -> Result<(), String> {
    if temp_name.is_empty() || temp_name.contains('/') || temp_name.len() > 240 {
        return Err("the registration temporary name is invalid".to_owned());
    }
    let mut current = registration.clone();
    current.version = REGISTRATION_VERSION;
    let bytes = serde_json::to_vec_pretty(&current)
        .map_err(|error| format!("cannot encode the removable registration: {error}"))?;
    if bytes.len() as u64 > MAX_REGISTRATION_BYTES {
        return Err("the removable registration exceeds its byte limit".to_owned());
    }
    let directory = store::open_control_directory(control)?
        .ok_or_else(|| format!("{} does not exist", control.display()))?;
    let temp = CString::new(temp_name).map_err(|error| error.to_string())?;
    let destination = CString::new(REGISTRATION).map_err(|error| error.to_string())?;
    validate_registration_destination(&directory, &destination)?;
    // SAFETY: `temp` is a live CString with initialized bytes through its
    // terminator, and `directory` owns a live descriptor for this call.
    // O_EXCL and O_NOFOLLOW make temporary creation exclusive and owned.
    let fd = unsafe {
        libc::openat(
            directory.as_raw_fd(),
            temp.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600,
        )
    };
    if fd < 0 {
        return Err(format!(
            "cannot create the registration temporary file: {}",
            std::io::Error::last_os_error()
        ));
    }
    // SAFETY: `fd` is a newly opened descriptor owned by this function.
    let mut file = unsafe { File::from_raw_fd(fd) };
    let write_result = file
        .write_all(&bytes)
        .and_then(|()| oxide_storage::disk_sync::file(&file, "removable registration"));
    if let Err(error) = write_result {
        drop(file);
        return Err(with_temp_cleanup(
            &directory,
            &temp,
            format!("cannot sync the removable registration: {error}"),
        ));
    }
    drop(file);
    if let Err(error) = validate_registration_destination(&directory, &destination) {
        return Err(with_temp_cleanup(&directory, &temp, error));
    }
    // SAFETY: both live CStrings contain initialized bytes through their
    // terminators, and `directory` owns a live descriptor. Both paths are
    // relative to the same already-open private control directory.
    if unsafe {
        libc::renameat(
            directory.as_raw_fd(),
            temp.as_ptr(),
            directory.as_raw_fd(),
            destination.as_ptr(),
        )
    } != 0
    {
        let error = format!(
            "cannot publish the removable registration: {}",
            std::io::Error::last_os_error()
        );
        return Err(with_temp_cleanup(&directory, &temp, error));
    }
    oxide_storage::disk_sync::directory(&directory, "control directory").map_err(|error| {
        format!(
            "the registration was published, but syncing its directory failed; durability is uncertain: {error}"
        )
    })
}

#[allow(unsafe_code, reason = "Uses libc fstatat, getuid")]
fn validate_registration_destination(
    directory: &File,
    destination: &CString,
) -> Result<(), String> {
    let mut metadata = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: `destination` is a live CString with initialized bytes through
    // its terminator; `directory` owns a live descriptor; and `metadata` is
    // aligned writable storage for one libc::stat. AT_SYMLINK_NOFOLLOW checks
    // the leaf without following it.
    let result = unsafe {
        libc::fstatat(
            directory.as_raw_fd(),
            destination.as_ptr(),
            metadata.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if result != 0 {
        let error = std::io::Error::last_os_error();
        return if error.kind() == std::io::ErrorKind::NotFound {
            Ok(())
        } else {
            Err(format!(
                "cannot inspect the removable registration: {error}"
            ))
        };
    }
    // SAFETY: fstatat initialized metadata after returning 0.
    let metadata = unsafe { metadata.assume_init() };
    // SAFETY: getuid has no preconditions.
    let uid = unsafe { libc::getuid() };
    if metadata.st_mode & libc::S_IFMT != libc::S_IFREG
        || metadata.st_uid != uid
        || metadata.st_mode & 0o077 != 0
    {
        return Err("the removable registration is not an owner-only regular file".to_owned());
    }
    Ok(())
}

#[allow(unsafe_code, reason = "Calls libc unlinkat")]
fn with_temp_cleanup(directory: &File, temp: &CString, error: String) -> String {
    // SAFETY: `temp` is a live CString with initialized bytes through its
    // terminator, and `directory` owns a live descriptor. The caller created
    // this exclusive temporary entry in that directory.
    if unsafe { libc::unlinkat(directory.as_raw_fd(), temp.as_ptr(), 0) } == 0 {
        error
    } else {
        format!(
            "{error}; cannot remove the registration temporary file: {}",
            std::io::Error::last_os_error()
        )
    }
}

pub fn registration(internal: &Store) -> Result<Option<Registration>, String> {
    read_registration(internal.control())
}

/// The registration recorded under one internal pool's control directory,
/// read without opening the pool, taking its lock or reconciling anything.
/// `oxide init` readiness uses it to name the pool a build would select
/// (oxide#182); an absent control directory is `None`.
pub fn registration_at(pool: &Path) -> Result<Option<Registration>, String> {
    read_registration(&pool.join(oxide_storage::lease::MANAGED_NAME))
}

/// Read an existing private registration without creating or migrating it.
pub(crate) fn read_registration(control: &Path) -> Result<Option<Registration>, String> {
    let Some(directory) = store::open_control_directory(control)? else {
        return Ok(None);
    };
    read_registration_at(&directory)
}

/// An older Oxide may have moved an area before publishing its new registration.
#[allow(unsafe_code, reason = "Calls libc fstatat")]
fn refuse_incomplete_relocation(directory: &File) -> Result<(), String> {
    let journal = c"pool-relocation.json";
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: the name and directory descriptor are live and stat is writable.
    let found = unsafe {
        libc::fstatat(
            directory.as_raw_fd(),
            journal.as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if found == 0 {
        return Err("a retired pool relocation is incomplete; inspect pool-relocation.json in the internal pool control directory".to_owned());
    }
    let error = std::io::Error::last_os_error();
    if error.kind() != ErrorKind::NotFound {
        return Err(format!("cannot check pool relocation state: {error}"));
    }
    Ok(())
}

/// Read a bounded registration through the verified control descriptor.
#[allow(unsafe_code, reason = "Uses libc getuid, openat")]
fn read_registration_at(directory: &File) -> Result<Option<Registration>, String> {
    refuse_incomplete_relocation(directory)?;
    let name = CString::new(REGISTRATION).map_err(|error| error.to_string())?;
    // SAFETY: `name` is a live CString with initialized bytes through its
    // terminator, and `directory` owns a live descriptor that anchors this
    // lookup inside the verified private control directory.
    let fd = unsafe {
        libc::openat(
            directory.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        let error = std::io::Error::last_os_error();
        return if error.kind() == std::io::ErrorKind::NotFound {
            Ok(None)
        } else {
            Err(format!("cannot read the removable registration: {error}"))
        };
    }
    // SAFETY: fd is newly opened and owned by this function.
    let file = unsafe { File::from_raw_fd(fd) };
    let metadata = file
        .metadata()
        .map_err(|error| format!("cannot read the removable registration: {error}"))?;
    // SAFETY: getuid has no preconditions.
    let uid = unsafe { libc::getuid() };
    if !metadata.is_file()
        || metadata.uid() != uid
        || metadata.mode() & 0o077 != 0
        || metadata.len() > MAX_REGISTRATION_BYTES
    {
        return Err("the removable registration is not a small owner-only regular file".to_owned());
    }
    let capacity = usize::try_from(metadata.len())
        .map_err(|_| "the removable registration exceeds its byte limit".to_owned())?;
    let mut bytes = Vec::with_capacity(capacity);
    file.take(MAX_REGISTRATION_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("cannot read the removable registration: {error}"))?;
    if bytes.len() as u64 > MAX_REGISTRATION_BYTES {
        return Err("the removable registration exceeds its byte limit".to_owned());
    }
    parse_registration(&bytes).map(Some)
}

/// Parse a stored registration of any readable version. Each version has its
/// own strict shape; v1 and v2 read with the default directory layout.
fn parse_registration(bytes: &[u8]) -> Result<Registration, String> {
    let invalid =
        |error: serde_json::Error| format!("the removable registration is invalid: {error}");
    let probe: VersionProbe = serde_json::from_slice(bytes).map_err(invalid)?;
    let registration = match probe.version {
        LEGACY_REGISTRATION_VERSION => serde_json::from_slice::<LegacyRegistration>(bytes)
            .map(Registration::from)
            .map_err(invalid)?,
        V2_REGISTRATION_VERSION => serde_json::from_slice::<V2Registration>(bytes)
            .map(Registration::from)
            .map_err(invalid)?,
        REGISTRATION_VERSION => serde_json::from_slice::<Registration>(bytes).map_err(invalid)?,
        _ => return Err("the removable registration has an unsupported version".to_owned()),
    };
    validate_layout_paths(&registration.payload_dir, &registration.outputs_dir)
        .map_err(|error| format!("the removable registration is invalid: {error}"))?;
    Ok(registration)
}

/// The payload and outputs directories must be two clean relative paths,
/// neither equal to nor nested in the other, so no output root can sit inside
/// the pool's payload or the reverse.
pub(crate) fn validate_layout_paths(payload_dir: &str, outputs_dir: &str) -> Result<(), String> {
    let payload = volume::relative_components(payload_dir)
        .map_err(|error| format!("the payload directory: {error}"))?;
    let outputs = volume::relative_components(outputs_dir)
        .map_err(|error| format!("the outputs directory: {error}"))?;
    if payload.starts_with(&outputs) || outputs.starts_with(&payload) {
        return Err(format!(
            "the payload directory {payload_dir} and the outputs directory {outputs_dir} must not be equal or nested in each other"
        ));
    }
    Ok(())
}

/// A removable registration (or its pool state) under another pool Oxide
/// knows of: the retired image pool's default path, the built-in default or
/// a pool created before a path change. Read-only: names only.
pub fn previous_registration(internal: &Store) -> Option<PathBuf> {
    let facts = Facts::from_env();
    let current = fs::canonicalize(&internal.pool).unwrap_or_else(|_| internal.pool.clone());
    config::legacy_default_pool(&facts)
        .into_iter()
        .chain(config::default_pool(&facts))
        .chain(config::known_pools(&facts))
        .find(|path| {
            let resolved = fs::canonicalize(path).unwrap_or_else(|_| path.clone());
            let control = path.join(oxide_storage::lease::MANAGED_NAME);
            resolved != current
                && (fs::symlink_metadata(control.join(REGISTRATION)).is_ok()
                    || fs::symlink_metadata(control.join(POOL_DIR)).is_ok())
        })
}

/// Whether the internal pool holds `slot`; otherwise a removable one may.
fn internal_holds(internal: &Store, slot: &str) -> Result<bool, String> {
    Ok(internal.ledger()?.slots.iter().any(|held| {
        held.slot_id == slot && held.state == oxide_storage::lease::SlotOccupancy::Held
    }))
}

/// Oxide never moves a registration or its ledger, and never creates a
/// second one that could claim the same volume.
pub fn previous_registration_refusal(previous: &Path) -> String {
    format!(
        "a removable volume is registered under the previous pool {}; Oxide does not move that registration or its ledger and will not create a second one. Before registering here: with the oxide build that used that pool, confirm `oxide status` shows no held slots or waiting commands for its removable pool, then retire the old registration as a separate step; its files stay until then",
        previous.display()
    )
}

/// Select the registered Barge location. Only positive drive absence uses
/// the internal pool, with a warning. Identity uncertainty and mismatch
/// refuse; byte pressure stays on the selected volume.
pub fn select(internal: Store) -> Result<Selected, String> {
    let Some(registration) = registration(&internal)? else {
        let note = previous_registration(&internal).map(|previous| {
            format!(
                "internal pool: the removable registration under the previous pool {} is not used; see `oxide status`",
                previous.display()
            )
        });
        return Ok(Selected {
            store: internal,
            note,
            removable: false,
            mode: None,
            fallback_reason: None,
            registration: None,
        });
    };
    let control = internal
        .control()
        .join(POOL_DIR)
        .join(oxide_storage::lease::MANAGED_NAME);
    let area = {
        // Declaration can import or update Barge state before pool open.
        // Acquire both gates together without retaining internal while waiting
        // for removable (oxide#528).
        let _guards = store::paired_publication_guards(internal.control(), &control)?;
        oxide_storage::timing::timed(oxide_storage::timing::Phase::RemovableDeclare, || {
            registered_area(&control, &registration)
        })?
    };
    let absent = match &area {
        None => true,
        Some(area) => match area.volume().state().map_err(|error| error.to_string())? {
            barge::VolumeState::Absent => true,
            barge::VolumeState::Present => false,
            barge::VolumeState::Mismatch { registered, found } => {
                return Err(format!("removable volume identity mismatch: expected {registered}, found {found}; refusing fallback"));
            }
        },
    };
    if absent {
        let reason = format!(
            "registered volume {} is absent",
            registration.mount_point.display()
        );
        return Ok(Selected {
            store: internal.with_sibling(&control, false),
            note: Some(format!("internal pool: {reason}")),
            removable: false,
            mode: Some(registration.mode),
            fallback_reason: Some(reason),
            registration: None,
        });
    }
    let area = area.ok_or("the removable storage area is unavailable")?;
    verify_location(&area, &registration)?;
    let store = Store::open_removable(
        &internal.control().join(POOL_DIR),
        registration.mount_point.join(registration.payload_dir()),
        internal.max_active(),
    )?;
    Ok(Selected {
        store: store.with_sibling(internal.control(), true),
        note: Some(format!(
            "removable volume {} selected",
            registration.mount_point.display()
        )),
        removable: true,
        mode: Some(registration.mode),
        fallback_reason: None,
        registration: Some(registration),
    })
}

/// Import the caller-validated legacy registration once, then let Barge own
/// identity and area routing. An absent legacy drive is left untouched until
/// it returns; a missing identity is an error, never absence.
fn registered_area(
    control: &Path,
    registration: &Registration,
) -> Result<Option<barge::Area>, String> {
    // Barge creates its state root with the umask, which leaves the removable
    // control directory readable by others and refused by the next open. Create
    // it owner-only first; an existing directory is still verified on open.
    store::ensure_private_dir(control)?;
    let storage = Storage::open(control)?;
    declare_registered_area(&storage, registration)
}

fn declare_registered_area(
    storage: &Storage,
    registration: &Registration,
) -> Result<Option<barge::Area>, String> {
    // Only a missing registration means "not yet imported". Any other read
    // failure is unknown state, which must refuse rather than re-import.
    match storage.barge().volume("pool") {
        Ok(volume) => {
            let spec = volume.spec();
            if spec.mount != registration.mount_point
                || !spec.uuid.eq_ignore_ascii_case(&registration.volume_uuid)
            {
                return Err("the Oxide registration differs from its Barge volume; refusing to reinterpret it".to_owned());
            }
            if volume.state().map_err(|error| error.to_string())? == barge::VolumeState::Present
                && (spec.reserve_bytes != registration.reserve_bytes
                    || spec.floor_bytes
                        != oxide_storage::storage::reserve_floor(registration.reserve_bytes))
            {
                storage.register_volume(
                    "pool",
                    &registration.mount_point,
                    Some(&registration.volume_uuid),
                    "",
                    registration.reserve_bytes,
                    oxide_storage::storage::reserve_floor(registration.reserve_bytes),
                )?;
            }
        }
        Err(error) if error.kind() == barge::ErrorKind::NotFound => {
            if oxide_storage::storage::OxideOs
                .volume_identity(&registration.mount_point)
                .map_err(|error| error.to_string())?
                .is_none()
            {
                return Ok(None);
            }
        }
        Err(error) => return Err(error.to_string()),
    }
    let config = AreaConfig::new("pool", &registration.mount_point, "pool")
        .uuid(Some(registration.volume_uuid.clone()))
        .folder(format!("{}/{SLOTS_FOLDER}", registration.payload_dir()))
        .soft_cap_bytes(Some(registration.cap_bytes))
        .reserve_bytes(registration.reserve_bytes)
        .floor_bytes(oxide_storage::storage::reserve_floor(
            registration.reserve_bytes,
        ));
    storage.declare(&config).map(Some)
}

fn require_location(area: &barge::Area) -> Result<PathBuf, String> {
    match area.location().map_err(|error| error.to_string())? {
        barge::Location::Volume(path) | barge::Location::Fallback(path) => Ok(path),
        barge::Location::Unavailable(reason) => Err(reason),
    }
}

fn verify_location(area: &barge::Area, registration: &Registration) -> Result<(), String> {
    require_location(area)?;
    if !volume::writable(&registration.mount_point)? {
        return Err("the volume is not writable".to_owned());
    }
    Ok(())
}

/// Passive status validates location without running pruning or admission.
fn usable_recorded(internal: &Store, registration: &Registration) -> Result<Store, String> {
    // Status observes platform facts without importing a registration or
    // declaring an area. It grants no hold, ownership or deletion authority.
    Binding::open(&registration.mount_point, Some(&registration.volume_uuid))?.verify()?;
    Store::open_recorded_removable(&internal.control().join(POOL_DIR), internal.max_active())
}

/// Pair the internal store with a registered removable pool's state, so
/// `oxide clean` waits for the checkout's removable builds too. Without a
/// registration the store is returned unchanged.
pub fn coordinate(internal: Option<Store>) -> Result<Option<Store>, String> {
    let Some(internal) = internal else {
        return Ok(None);
    };
    if registration(&internal)?.is_none() {
        return Ok(Some(internal));
    }
    let control = removable_control(internal.control());
    Ok(Some(internal.with_sibling(&control, false)))
}

/// One pool that `oxide clean --slots` reads.
pub struct SlotPool {
    pub store: Store,
    /// The removable pool, whose slot numbers are its own.
    pub removable: bool,
    /// Why its slots are kept: the registered volume is away, so none of them
    /// can be evicted now.
    pub away: Option<String>,
}

/// The pools `oxide clean --slots` reads: the internal pool and, when a
/// removable pool is registered, that pool too. Its volume is validated as a
/// build validates it. When the volume is away, its recorded state is read
/// without the volume, so its slots are still reported, with that reason.
pub fn slot_pools(internal: &Store) -> Result<Vec<SlotPool>, String> {
    let Some(registration) = registration(internal)? else {
        return Ok(vec![SlotPool {
            store: internal.clone(),
            removable: false,
            away: None,
        }]);
    };
    let removable = match select(internal.clone())? {
        Selected {
            removable: true,
            store,
            ..
        } => SlotPool {
            store,
            removable: true,
            away: None,
        },
        _ => SlotPool {
            store: Store::open_recorded_removable(
                &internal.control().join(POOL_DIR),
                internal.max_active(),
            )?,
            removable: true,
            away: Some(format!(
                "removable volume {} is away; its slots are kept until it returns",
                registration.mount_point.display()
            )),
        },
    };
    let control = removable_control(internal.control());
    Ok(vec![
        SlotPool {
            store: internal.clone().with_sibling(&control, false),
            removable: false,
            away: None,
        },
        removable,
    ])
}

/// Retire `checkout`'s sole-use idle slots across the internal pool and the
/// registered removable pool, as `oxide clean --slots` does. The seam the
/// command and its regression tests both run.
pub fn retire_sole_use_slots(
    internal: &Store,
    checkout: &Path,
    dry_run: bool,
) -> Result<crate::store::SlotClean, String> {
    let pools = slot_pools(internal)?;
    let reaches: Vec<crate::store::Reach<'_>> = pools
        .iter()
        .map(|pool| crate::store::Reach {
            removable: pool.removable,
            away: pool.away.as_deref(),
        })
        .collect();
    let scoped: Vec<(&Store, crate::store::Reach<'_>)> = pools
        .iter()
        .zip(reaches)
        .map(|(pool, reach)| (&pool.store, reach))
        .collect();
    crate::store::retire_across(&scoped, checkout, dry_run)
}

/// The removable pool's control directory, kept in the internal pool's
/// control directory so it stays readable while the volume is away.
pub fn removable_control(internal_control: &Path) -> PathBuf {
    internal_control
        .join(POOL_DIR)
        .join(oxide_storage::lease::MANAGED_NAME)
}

/// A registered removable pool as `status` shows it, before printing.
pub struct RemovableStatus {
    /// Registration lines: the first is the pool's identity, the rest are
    /// indented details.
    pub lines: Vec<String>,
    /// The record of the pool: its internal ledger and control state, opened
    /// without the pool lock, reconciliation or a volume probe. In measured
    /// mode the volume is verified first and the same recorded store is used
    /// for the walks; `Err` is why it is not available.
    pub recorded: Result<Store, String>,
    /// Whether the registered mount point exists right now. Already-indented
    /// observation only: it says nothing about write access, identity or
    /// reserve.
    pub present: bool,
    /// The configured drive mode, from the registration.
    pub mode: DriveMode,
    /// The registered mount point.
    pub mount_point: PathBuf,
    /// Its control directory, internal, readable while the volume is away.
    pub control: PathBuf,
}

/// The registration and recorded pool of the removable volume, `None` when
/// none is registered. Prints nothing. A recorded status never probes the
/// volume; a measured status verifies it exactly as a build would, then
/// reads and walks it without reconciling.
pub fn status(internal: &Store, measured: bool) -> Result<Option<RemovableStatus>, String> {
    let Some(registration) = registration(internal)? else {
        return Ok(None);
    };
    let mode = registration.mode;
    let mut lines = vec![
        format!(
            "{} volume {} container {} (mode: {})",
            registration.mount_point.display(),
            registration.volume_uuid,
            registration.container_uuid,
            registration.mode
        ),
        format!(
            "  backend {}: {}",
            Backend::ApfsVolume.tag(),
            Backend::ApfsVolume.bound()
        ),
    ];
    let quota = registration
        .quota_bytes
        .map_or_else(|| "none".to_owned(), |bytes| format!("{} MiB", bytes / MIB));
    let capacity = registration.capacity_bytes.map_or_else(
        || "unknown".to_owned(),
        |bytes| format!("{} MiB", bytes / MIB),
    );
    lines.push(format!(
        "  reserve {} MiB, Oxide admission cap {} MiB; at registration: volume capacity {capacity} (shared, not an Oxide quota), APFS quota {quota}",
        registration.reserve_bytes / MIB,
        registration.cap_bytes / MIB
    ));
    let present = fs::symlink_metadata(&registration.mount_point).is_ok();
    let recorded = if measured {
        usable_recorded(internal, &registration)
    } else {
        Store::open_recorded_removable(&internal.control().join(POOL_DIR), internal.max_active())
    };
    if measured && recorded.is_ok() {
        let space = volume::observe_path(&registration.mount_point)
            .ok()
            .and_then(|facts| facts.available_bytes.zip(facts.capacity_bytes));
        let now = space.map_or_else(
            || "unknown".to_owned(),
            |(available, capacity)| {
                format!("{} of {} MiB available", available / MIB, capacity / MIB)
            },
        );
        lines.push(format!("  volume now: {now}"));
    } else if !measured {
        lines.push("  volume now: not checked by status; use `oxide status --measure`".to_owned());
    }
    Ok(Some(RemovableStatus {
        lines,
        recorded,
        present,
        mode,
        mount_point: registration.mount_point.clone(),
        control: internal
            .control()
            .join(POOL_DIR)
            .join(oxide_storage::lease::MANAGED_NAME),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Barrier};

    static TEST_DIRECTORY_ID: AtomicU64 = AtomicU64::new(0);

    struct TestControl(PathBuf);

    impl TestControl {
        fn new() -> Self {
            loop {
                let id = TEST_DIRECTORY_ID.fetch_add(1, Ordering::Relaxed);
                let root = crate::test_fixture::temp_dir()
                    .join(format!("oxide-drive-mode-{}-{id}", std::process::id()));
                match fs::create_dir(&root) {
                    Ok(()) => {
                        let control = root.join("oxide-managed");
                        fs::create_dir(&control).unwrap();
                        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
                        fs::set_permissions(&control, fs::Permissions::from_mode(0o700)).unwrap();
                        return Self(control);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(error) => panic!("cannot create drive-mode test fixture: {error}"),
                }
            }
        }
    }

    impl Drop for TestControl {
        fn drop(&mut self) {
            if let Some(root) = self.0.parent() {
                let _ = fs::remove_dir_all(root);
            }
        }
    }

    #[test]
    fn registered_barge_location_refuses_absence_and_wrong_volume() {
        let temp = crate::test_fixture::TempDir::new("oxide-removable-location").unwrap();
        let mount = temp.path().join("drive");
        fs::create_dir(&mount).unwrap();
        let mut registration = registration(DriveMode::Permanent);
        registration.mount_point = mount.clone();
        registration.reserve_bytes = 20 << 30;
        let os = barge::FakeOs::with_volume(&mount, &registration.volume_uuid, 100 << 30);
        let storage = Storage::open_with(
            temp.path().join("state"),
            Arc::new(os.clone()),
            Arc::new(barge::ManualClock::new(1)),
        )
        .unwrap();
        storage
            .register_volume(
                "pool",
                &mount,
                Some(&registration.volume_uuid),
                "",
                registration.reserve_bytes,
                oxide_storage::storage::reserve_floor(registration.reserve_bytes),
            )
            .unwrap();
        let area = declare_registered_area(&storage, &registration)
            .unwrap()
            .unwrap();
        assert_eq!(
            require_location(&area).unwrap(),
            mount.join("oxide-pool/slots")
        );
        os.set_uuid(&mount, None);
        assert!(require_location(&area).unwrap_err().contains("absent"));
        os.set_uuid(&mount, Some("11111111-2222-3333-4444-555555555555"));
        assert!(require_location(&area)
            .unwrap_err()
            .contains("not the registered"));
        os.set_uuid(&mount, Some(&registration.volume_uuid));
        assert_eq!(
            require_location(&area).unwrap(),
            mount.join("oxide-pool/slots")
        );
    }

    #[test]
    fn low_space_stays_on_registered_volume_and_admission_refuses_at_floor() {
        let temp = crate::test_fixture::TempDir::new("oxide-removable-floor").unwrap();
        let mount = temp.path().join("drive");
        fs::create_dir(&mount).unwrap();
        let mut registration = registration(DriveMode::Ephemeral);
        registration.mount_point = mount.clone();
        registration.reserve_bytes = 1 << 20;
        let os = barge::FakeOs::with_volume(&mount, &registration.volume_uuid, 0);
        let storage = Storage::open_with(
            temp.path().join("state"),
            Arc::new(os.clone()),
            Arc::new(barge::ManualClock::new(1)),
        )
        .unwrap();
        storage
            .register_volume(
                "pool",
                &mount,
                Some(&registration.volume_uuid),
                "",
                registration.reserve_bytes,
                oxide_storage::storage::reserve_floor(registration.reserve_bytes),
            )
            .unwrap();
        let area = declare_registered_area(&storage, &registration)
            .unwrap()
            .unwrap();
        assert_eq!(
            require_location(&area).unwrap(),
            mount.join("oxide-pool/slots")
        );
        assert!(storage.admit("pool").is_err());
    }

    fn legacy_registration_bytes() -> Vec<u8> {
        br#"{
            "version": 1,
            "mount_point": "/Volumes/OxideDriveModeTest",
            "volume_uuid": "A6AC3ED7-33EA-46B4-8082-7254CF291ED2",
            "container_uuid": "A6AC3ED7-33EA-46B4-8082-7254CF291ED2",
            "reserve_bytes": 1048576,
            "cap_bytes": 1048576,
            "quota_bytes": null,
            "capacity_bytes": null,
            "registered_ms": 17
        }"#
        .to_vec()
    }

    fn registration(mode: DriveMode) -> Registration {
        Registration {
            payload_dir: "oxide-pool".to_owned(),
            outputs_dir: "oxide-outputs".to_owned(),
            version: REGISTRATION_VERSION,
            mount_point: PathBuf::from("/Volumes/OxideDriveModeTest"),
            volume_uuid: "A6AC3ED7-33EA-46B4-8082-7254CF291ED2".to_owned(),
            container_uuid: "A6AC3ED7-33EA-46B4-8082-7254CF291ED2".to_owned(),
            reserve_bytes: 1 << 20,
            cap_bytes: 1 << 20,
            quota_bytes: None,
            capacity_bytes: None,
            registered_ms: 17,
            mode,
        }
    }

    fn store_registration(control: &Path, bytes: &[u8]) {
        let path = control.join(REGISTRATION);
        fs::write(&path, bytes).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    }

    #[test]
    fn only_role_less_volumes_register() {
        assert!(refuse_roles(&[]).is_ok());
        let backup = refuse_roles(&["Backup"]).unwrap_err();
        assert!(backup.contains("Backup"), "{backup}");
        for role in ["Data", "System", "Preboot", "Recovery", "VM", "Update"] {
            assert!(refuse_roles(&[role]).is_err(), "{role}");
        }
    }

    fn identity(container: &str, roles: &[&str]) -> DiskIdentity {
        DiskIdentity {
            container_uuid: container.to_owned(),
            container_ref: "disk13".to_owned(),
            data_container_ref: "disk3".to_owned(),
            roles: roles.iter().map(|role| (*role).to_owned()).collect(),
            quota_bytes: None,
        }
    }

    /// Injected metadata: registration and `describe` refuse a volume with a
    /// refused APFS role or one in the boot/data container. Selection does not
    /// repeat this check; the registered UUID pins the volume.
    #[test]
    fn identity_refuses_boot_container_and_refused_roles() {
        let registered = "7CADDF63-E2EA-4EF5-8D0B-889B7E829171";
        assert!(check_identity(&identity(registered, &[])).is_ok());
        let backup = check_identity(&identity(registered, &["Backup"])).unwrap_err();
        assert!(backup.contains("Backup"), "{backup}");
        let mut internal = identity(registered, &[]);
        internal.container_ref = "disk3".to_owned();
        assert!(check_identity(&internal).is_err());
    }

    #[test]
    fn sizes_are_explicit_units() {
        assert_eq!(size("--reserve", "1GiB"), Ok(1024 * MIB));
        assert_eq!(size("--reserve", "100GB"), Ok(100_000_000_000));
        assert_eq!(size("--cap", "750000000000"), Ok(750_000_000_000));
        for invalid in [
            "",
            "0",
            "1.5GiB",
            "-1",
            "1gb",
            "18446744073709551616",
            "99999999999TiB",
        ] {
            let error = size("--reserve", invalid).unwrap_err();
            assert!(error.contains("--reserve"), "{error}");
        }
    }

    #[test]
    fn legacy_v1_reads_as_ephemeral_without_migrating_bytes() {
        let control = TestControl::new();
        let bytes = legacy_registration_bytes();
        store_registration(&control.0, &bytes);

        let loaded = read_registration(&control.0).unwrap().unwrap();
        assert_eq!(loaded.version, LEGACY_REGISTRATION_VERSION);
        assert_eq!(loaded.mode, DriveMode::Ephemeral);
        assert_eq!(fs::read(control.0.join(REGISTRATION)).unwrap(), bytes);
    }

    #[test]
    fn v2_requires_a_known_mode_and_rejects_legacy_mode_fields() {
        let current = serde_json::to_value(registration(DriveMode::Permanent)).unwrap();
        let parsed = parse_registration(&serde_json::to_vec(&current).unwrap()).unwrap();
        assert_eq!(parsed.mode, DriveMode::Permanent);

        let mut missing_mode = current.clone();
        missing_mode.as_object_mut().unwrap().remove("mode");
        assert!(parse_registration(&serde_json::to_vec(&missing_mode).unwrap()).is_err());

        let mut unknown_mode = current.clone();
        unknown_mode["mode"] = serde_json::Value::String("sometimes".to_owned());
        assert!(parse_registration(&serde_json::to_vec(&unknown_mode).unwrap()).is_err());

        let mut unknown_version = current.clone();
        unknown_version["version"] = serde_json::Value::Number(4.into());
        let error = parse_registration(&serde_json::to_vec(&unknown_version).unwrap()).unwrap_err();
        assert!(error.contains("unsupported version"), "{error}");

        let mut unknown_field = current;
        unknown_field["new_field"] = serde_json::Value::Bool(true);
        assert!(parse_registration(&serde_json::to_vec(&unknown_field).unwrap()).is_err());

        let mut legacy_with_mode: serde_json::Value =
            serde_json::from_slice(&legacy_registration_bytes()).unwrap();
        legacy_with_mode["mode"] = serde_json::Value::String("permanent".to_owned());
        assert!(parse_registration(&serde_json::to_vec(&legacy_with_mode).unwrap()).is_err());

        let v2_bytes = serde_json::to_vec(&registration(DriveMode::Permanent)).unwrap();
        assert!(serde_json::from_slice::<LegacyRegistration>(&v2_bytes).is_err());
    }

    #[test]
    fn writing_a_legacy_record_publishes_current_version_with_explicit_mode() {
        let control = TestControl::new();
        let legacy = parse_registration(&legacy_registration_bytes()).unwrap();
        write_registration(&control.0, &legacy).unwrap();

        let bytes = fs::read(control.0.join(REGISTRATION)).unwrap();
        let persisted: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(persisted["version"], REGISTRATION_VERSION);
        assert_eq!(persisted["mode"], "ephemeral");
        assert_eq!(persisted["payload_dir"], PAYLOAD_DIR);
        assert_eq!(persisted["outputs_dir"], crate::outputs::EXTERNAL_DIR);
        let reread = read_registration(&control.0).unwrap().unwrap();
        assert_eq!(reread.version, REGISTRATION_VERSION);
        assert_eq!(reread.payload_dir(), PAYLOAD_DIR);
    }

    #[test]
    fn failed_update_before_rename_preserves_registration_and_temp_bytes() {
        let control = TestControl::new();
        let original = serde_json::to_vec_pretty(&registration(DriveMode::Ephemeral)).unwrap();
        store_registration(&control.0, &original);
        let blocked_temp = control.0.join("removable.json.tmp.blocked");
        fs::write(&blocked_temp, b"owned by a prior attempt").unwrap();
        fs::set_permissions(&blocked_temp, fs::Permissions::from_mode(0o600)).unwrap();

        let error = write_registration_with_temp_name(
            &control.0,
            &registration(DriveMode::Permanent),
            "removable.json.tmp.blocked",
        )
        .unwrap_err();
        assert!(error.contains("cannot create"), "{error}");
        assert_eq!(fs::read(control.0.join(REGISTRATION)).unwrap(), original);
        assert_eq!(fs::read(blocked_temp).unwrap(), b"owned by a prior attempt");
    }

    #[test]
    fn registration_writer_refuses_to_replace_a_symlink() {
        let control = TestControl::new();
        let target = control.0.join("registration-target");
        fs::write(&target, b"outside registration bytes").unwrap();
        let destination = control.0.join(REGISTRATION);
        std::os::unix::fs::symlink(&target, &destination).unwrap();

        let error =
            write_registration(&control.0, &registration(DriveMode::Permanent)).unwrap_err();
        assert!(error.contains("owner-only regular file"), "{error}");
        assert!(fs::symlink_metadata(&destination)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read(&target).unwrap(), b"outside registration bytes");
    }

    #[test]
    fn set_mode_refuses_missing_registration_without_creating_one() {
        let control = TestControl::new();
        let error = set_mode_in_control(&control.0, DriveMode::Permanent).unwrap_err();
        assert!(error.contains("no removable pool is registered"), "{error}");
        assert!(!control.0.join(REGISTRATION).exists());
    }

    #[test]
    fn concurrent_mode_updates_publish_one_complete_v2_record() {
        let control = TestControl::new();
        let initial = serde_json::to_vec_pretty(&registration(DriveMode::Ephemeral)).unwrap();
        store_registration(&control.0, &initial);
        let path = Arc::new(control.0.clone());
        let start = Arc::new(Barrier::new(3));
        let mut writers = Vec::new();
        for mode in [DriveMode::Permanent, DriveMode::Ephemeral] {
            let path = Arc::clone(&path);
            let start = Arc::clone(&start);
            writers.push(std::thread::spawn(move || {
                start.wait();
                set_mode_in_control(&path, mode)
            }));
        }
        start.wait();
        for writer in writers {
            writer.join().unwrap().unwrap();
        }

        let final_registration = read_registration(&control.0).unwrap().unwrap();
        assert_eq!(final_registration.version, REGISTRATION_VERSION);
        assert!(matches!(
            final_registration.mode,
            DriveMode::Permanent | DriveMode::Ephemeral
        ));
        assert_eq!(
            final_registration.mount_point,
            registration(DriveMode::Ephemeral).mount_point
        );
        assert_eq!(final_registration.reserve_bytes, 1 << 20);
        assert_eq!(final_registration.cap_bytes, 1 << 20);
        assert!(parse_registration(&fs::read(control.0.join(REGISTRATION)).unwrap()).is_ok());
    }

    #[test]
    fn an_incomplete_legacy_relocation_refuses_to_read_the_registration() {
        let control = TestControl::new();
        let registration = registration(DriveMode::Ephemeral);
        write_registration(&control.0, &registration).unwrap();
        let journal = control.0.join("pool-relocation.json");
        fs::write(&journal, b"interrupted move").unwrap();

        let error = read_registration(&control.0).unwrap_err();
        assert!(error.contains("pool-relocation.json"), "{error}");
        assert_eq!(fs::read(&journal).unwrap(), b"interrupted move");
    }

    /// A registration whose Barge state cannot be read refuses, even when the
    /// drive is absent. Treating that state as "not yet registered" would fall
    /// back to the internal pool without a positive absence.
    #[test]
    fn an_unreadable_barge_registration_refuses_even_when_the_drive_is_absent() {
        let temp = crate::test_fixture::TempDir::new("oxide-removable-unreadable").unwrap();
        let mount = temp.path().join("drive");
        fs::create_dir(&mount).unwrap();
        let mut registration = registration(DriveMode::Ephemeral);
        registration.mount_point = mount.clone();
        registration.reserve_bytes = 1 << 20;
        let os = barge::FakeOs::with_volume(&mount, &registration.volume_uuid, 0);
        let state = temp.path().join("state");
        let storage = Storage::open_with(
            state.clone(),
            Arc::new(os.clone()),
            Arc::new(barge::ManualClock::new(1)),
        )
        .unwrap();
        storage
            .register_volume(
                "pool",
                &mount,
                Some(&registration.volume_uuid),
                "",
                registration.reserve_bytes,
                oxide_storage::storage::reserve_floor(registration.reserve_bytes),
            )
            .unwrap();
        os.set_uuid(&mount, None);
        fs::write(state.join("volumes.json"), b"{not json").unwrap();

        let error = declare_registered_area(&storage, &registration).unwrap_err();

        assert!(error.contains("volumes.json"), "{error}");
    }

    #[test]
    fn startup_refusal_for_eacces_says_access_was_refused_without_the_macos_hint() {
        use std::os::unix::fs::PermissionsExt;

        let temp = crate::test_fixture::TempDir::new("oxide-removable-eacces").unwrap();
        let internal = Store::for_tests(&temp.path().join("internal"));
        let removable = internal.control().join(POOL_DIR);
        fs::create_dir_all(&removable).unwrap();
        fs::set_permissions(&removable, fs::Permissions::from_mode(0o700)).unwrap();
        let mount = temp.path().join("blocked-volume");
        fs::create_dir(&mount).unwrap();
        let mut registration = registration(DriveMode::Ephemeral);
        registration.mount_point = mount.clone();
        store_registration(
            internal.control(),
            &serde_json::to_vec(&registration).unwrap(),
        );
        fs::set_permissions(&mount, fs::Permissions::from_mode(0o000)).unwrap();
        let error = select(internal)
            .err()
            .expect("a permission refusal refuses, never falls back");
        fs::set_permissions(&mount, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(error.contains("access was refused"), "{error}");
        assert!(!error.contains("macOS may be blocking"), "{error}");
        assert!(!error.contains("Removable Volumes"), "{error}");
        assert!(!error.contains("is absent"), "{error}");
    }

    /// A failed registration removes the pool directory and the drive folders
    /// it created, so the next attempt is not blocked by a leftover.
    #[test]
    fn a_failed_registration_rolls_back_only_what_it_created() {
        let temp = crate::test_fixture::TempDir::new("oxide-removable-rollback").unwrap();
        let pool = temp.path().join("removable");
        fs::create_dir_all(pool.join("nested")).unwrap();
        fs::write(pool.join("config.json"), b"{}").unwrap();
        let mount = temp.path().join("drive");
        fs::create_dir_all(mount.join("oxide-pool/slots")).unwrap();
        let created = Created {
            payload: true,
            slots: true,
        };

        let error = roll_back_registration(&pool, &mount, PAYLOAD_DIR, &created, "boom".to_owned());

        assert!(error.contains("left unverified paths untouched"));
        assert!(pool.exists());
        assert!(mount.join("oxide-pool").exists());
        assert!(mount.is_dir());
    }

    #[test]
    fn creation_probe_does_not_treat_unreadable_paths_as_absent() {
        let temp = crate::test_fixture::TempDir::new("oxide-removable-unknown").unwrap();
        let loop_path = temp.path().join("loop");
        std::os::unix::fs::symlink(&loop_path, &loop_path).unwrap();
        let created = Created::note(&loop_path, PAYLOAD_DIR);
        assert!(!created.payload && !created.slots);
    }

    #[test]
    fn a_rollback_keeps_drive_folders_that_predate_the_attempt() {
        let temp = crate::test_fixture::TempDir::new("oxide-removable-preexisting").unwrap();
        let pool = temp.path().join("removable");
        fs::create_dir(&pool).unwrap();
        let mount = temp.path().join("drive");
        fs::create_dir_all(mount.join("oxide-pool/slots")).unwrap();
        fs::write(mount.join("oxide-pool/slots/keep"), b"operator data").unwrap();
        let created = Created {
            payload: false,
            slots: false,
        };

        roll_back_registration(&pool, &mount, PAYLOAD_DIR, &created, "boom".to_owned());

        assert!(pool.exists());
        assert_eq!(
            fs::read(mount.join("oxide-pool/slots/keep")).unwrap(),
            b"operator data"
        );
    }
}

#[cfg(test)]
mod layout_tests {
    use super::*;

    const VOLUME: &str = "A6AC3ED7-33EA-46B4-8082-7254CF291ED2";

    fn common(version: u32) -> String {
        format!(
            r#""version":{version},"mount_point":"/Volumes/OxideLayout","volume_uuid":"{VOLUME}","container_uuid":"{VOLUME}","reserve_bytes":1048576,"cap_bytes":1048576,"quota_bytes":null,"capacity_bytes":null,"registered_ms":17"#
        )
    }

    fn v3(payload: &str, outputs: &str) -> Vec<u8> {
        format!(
            r#"{{{},"mode":"permanent","payload_dir":"{payload}","outputs_dir":"{outputs}"}}"#,
            common(3)
        )
        .into_bytes()
    }

    #[test]
    fn v1_and_v2_registrations_read_with_the_default_layout() {
        let v1 = format!(r"{{{}}}", common(1));
        let v1 = parse_registration(v1.as_bytes()).unwrap();
        assert_eq!(v1.mode, DriveMode::Ephemeral);
        assert_eq!(v1.payload_dir(), PAYLOAD_DIR);
        assert_eq!(v1.outputs_dir(), crate::outputs::EXTERNAL_DIR);

        let v2 = format!(r#"{{{},"mode":"permanent"}}"#, common(2));
        let v2 = parse_registration(v2.as_bytes()).unwrap();
        assert_eq!(v2.mode, DriveMode::Permanent);
        assert_eq!(v2.payload_dir(), "oxide-pool");
        assert_eq!(v2.outputs_dir(), "oxide-outputs");

        let refused = format!(r#"{{{},"mode":"permanent","payload_dir":"x"}}"#, common(2));
        assert!(parse_registration(refused.as_bytes()).is_err());
    }

    #[test]
    fn v3_registration_carries_nested_paths() {
        let parsed = parse_registration(&v3("builds/oxide/pool", "builds/oxide/outputs")).unwrap();
        assert_eq!(parsed.payload_dir(), "builds/oxide/pool");
        assert_eq!(parsed.outputs_dir(), "builds/oxide/outputs");
        assert_eq!(parsed.version, REGISTRATION_VERSION);
        let bytes = serde_json::to_vec(&parsed).unwrap();
        let again = parse_registration(&bytes).unwrap();
        assert_eq!(again.payload_dir(), parsed.payload_dir());
        assert_eq!(again.outputs_dir(), parsed.outputs_dir());
    }

    #[test]
    fn v3_layout_must_be_clean_disjoint_and_present() {
        for (payload, outputs) in [
            ("../escape", "oxide-outputs"),
            ("/abs", "oxide-outputs"),
            ("a//b", "oxide-outputs"),
            ("builds/oxide/pool", "builds/oxide/pool"),
            ("builds/oxide", "builds/oxide/outputs"),
            ("builds/oxide/pool", "builds/oxide"),
        ] {
            assert!(
                parse_registration(&v3(payload, outputs)).is_err(),
                "{payload} / {outputs} must refuse"
            );
        }
        let missing = format!(r#"{{{},"mode":"permanent"}}"#, common(3));
        assert!(parse_registration(missing.as_bytes()).is_err());
        assert!(parse_registration(br#"{"version":4}"#).is_err());
        // Siblings that share a textual prefix are disjoint components.
        assert!(validate_layout_paths("builds/oxide/pool", "builds/oxide/pool2").is_ok());
    }

    #[test]
    fn register_refuses_an_unsafe_layout_before_any_effect() {
        for arguments in [
            [
                "--payload-dir",
                "../escape",
                "--outputs-dir",
                "oxide-outputs",
            ],
            ["--payload-dir", "oxide-pool", "--outputs-dir", "/abs"],
            [
                "--payload-dir",
                "builds/oxide",
                "--outputs-dir",
                "builds/oxide/outputs",
            ],
        ] {
            let mut args: Vec<OsString> = vec![
                "register-removable".into(),
                "/Volumes/OxideLayoutNotMounted".into(),
                "--reserve".into(),
                "1MiB".into(),
                "--cap".into(),
                "1MiB".into(),
            ];
            args.extend(arguments.iter().map(OsString::from));
            let error = run(&args).unwrap_err();
            assert!(
                error.contains("payload directory") || error.contains("outputs directory"),
                "{error}"
            );
        }
    }
}

#[cfg(test)]
mod nested_tests {
    use super::*;
    use std::sync::Arc;

    fn nested_registration(mount: &Path) -> Registration {
        Registration {
            version: REGISTRATION_VERSION,
            mount_point: mount.to_path_buf(),
            volume_uuid: "A6AC3ED7-33EA-46B4-8082-7254CF291ED2".to_owned(),
            container_uuid: "A6AC3ED7-33EA-46B4-8082-7254CF291ED2".to_owned(),
            reserve_bytes: 20 << 30,
            cap_bytes: 1 << 20,
            quota_bytes: None,
            capacity_bytes: None,
            registered_ms: 17,
            mode: DriveMode::Permanent,
            payload_dir: "builds/oxide/pool".to_owned(),
            outputs_dir: "builds/oxide/outputs".to_owned(),
        }
    }

    #[test]
    fn nested_payload_declares_and_locates_its_slots_under_the_nested_directory() {
        let temp = crate::test_fixture::TempDir::new("oxide-removable-nested").unwrap();
        let mount = temp.path().join("drive");
        fs::create_dir(&mount).unwrap();
        let registration = nested_registration(&mount);
        let os = barge::FakeOs::with_volume(&mount, &registration.volume_uuid, 100 << 30);
        let storage = Storage::open_with(
            temp.path().join("state"),
            Arc::new(os.clone()),
            Arc::new(barge::ManualClock::new(1)),
        )
        .unwrap();
        storage
            .register_volume(
                "pool",
                &mount,
                Some(&registration.volume_uuid),
                "",
                registration.reserve_bytes,
                oxide_storage::storage::reserve_floor(registration.reserve_bytes),
            )
            .unwrap();
        let area = declare_registered_area(&storage, &registration)
            .unwrap()
            .unwrap();
        assert_eq!(
            require_location(&area).unwrap(),
            mount.join("builds/oxide/pool/slots")
        );
    }

    #[test]
    fn failed_nested_registration_reports_every_intermediate_parent() {
        let temp = crate::test_fixture::TempDir::new("oxide-removable-residue").unwrap();
        let mount = temp.path().join("drive");
        fs::create_dir_all(mount.join("builds/oxide/pool/slots")).unwrap();
        let pool = temp.path().join("pool");
        let created = Created::note(&mount, "builds/oxide/pool");
        let message = roll_back_registration(
            &pool,
            &mount,
            "builds/oxide/pool",
            &created,
            "boom".to_owned(),
        );
        let retained: Vec<String> = message
            .rsplit("untouched: ")
            .next()
            .unwrap()
            .split(", ")
            .map(str::to_owned)
            .collect();
        let expected: Vec<String> = [
            "builds",
            "builds/oxide",
            "builds/oxide/pool",
            "builds/oxide/pool/slots",
        ]
        .iter()
        .map(|relative| mount.join(relative).display().to_string())
        .collect();
        assert_eq!(retained, expected, "{message}");
    }
}
