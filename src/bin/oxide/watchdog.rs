//! Best-effort host-reserve watchdog for builds on a budget-only pool.
//!
//! A directory pool has no OS ceiling. While a supervised build runs, the
//! watchdog samples the caller-available bytes of the pool filesystem with
//! `statfs` about once a second. Below the trigger (20 GiB protected reserve
//! plus a 2 GiB margin) it sends TERM to Cargo's process group, then KILL
//! after a bounded grace. It never walks the slot. Sampling cannot stop a
//! faster writer, or another process, from going past the trigger or even
//! the reserve; the report states what was observed.
//!
//! On a removable pool the same stop runs when the volume disappears: about
//! once a second it checks that the mount root still opens as the uuid the
//! build started on. If access is refused, it checks the bound mount in the
//! kernel table instead. A program whose executable lived
//! on a forcibly removed volume can spin instead of exiting, so without the
//! stop the wait for Cargo's group would never end (oxide#098).

use crate::store::{GIB, HOST_RESERVE_BYTES};
use oxide_storage::storage::judge_mount_identity;
use oxide_storage::volume::{self, FailureKind, MountIdentity};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Safety margin above the protected reserve.
pub const MARGIN_BYTES: u64 = 2 * GIB;
pub(crate) const INTERVAL: Duration = Duration::from_secs(1);
/// TERM to KILL.
const GRACE: Duration = Duration::from_secs(2);
/// KILL to giving up on positive closure: the slot then stays held.
const CLOSE_BOUND: Duration = Duration::from_secs(10);

enum Source {
    Statfs(PathBuf),
    #[cfg(all(debug_assertions, feature = "test-fixture-pools"))]
    Fixture,
    Volume(VolumeWatch),
    /// Debug builds only: `OXIDE_TEST_WATCHDOG_READINGS` names a file holding
    /// the available-bytes reading, so the fixture proof never consumes host
    /// space to reach a trigger.
    #[cfg(debug_assertions)]
    Injected(PathBuf),
}

/// Why a removable volume sample stopped the group.
#[derive(Clone, Debug, Eq, PartialEq)]
enum VolumeFailure {
    Absent,
    Different,
    Refused(volume::Error, String),
    Unchecked(String),
}

impl VolumeFailure {
    fn from_observation(error: volume::Error) -> Self {
        match error.kind() {
            FailureKind::NotFound => Self::Absent,
            FailureKind::OperationNotPermitted | FailureKind::PermissionDenied => Self::Refused(
                error,
                "no mount identity could be bound at command start".to_owned(),
            ),
            FailureKind::Other => Self::Unchecked(error.to_string()),
        }
    }
}

enum Sampled {
    Reading(u64),
    VolumeHealthy,
    Failed(Option<VolumeFailure>),
}

enum VolumeNotice {
    Refused(String),
    Recovered(String),
}

#[derive(Clone)]
struct VolumeSample {
    uuid: String,
    identity: MountIdentity,
}

struct VolumeWatch {
    mount: PathBuf,
    uuid: String,
    bound: Result<MountIdentity, VolumeFailure>,
    refusal: Option<volume::Error>,
    #[cfg(test)]
    injected: Option<Box<InjectedVolume>>,
}

#[cfg(test)]
struct InjectedVolume {
    observation: Result<Option<VolumeSample>, volume::Error>,
    table: Result<Option<MountIdentity>, String>,
}

impl VolumeWatch {
    fn observe(&self) -> Result<Option<VolumeSample>, volume::Error> {
        #[cfg(test)]
        if let Some(injected) = &self.injected {
            return injected.observation.clone();
        }
        observe_mount(&self.mount)
    }

    fn mounted_identity(&self) -> Result<Option<MountIdentity>, String> {
        #[cfg(test)]
        if let Some(injected) = &self.injected {
            return injected.table.clone();
        }
        volume::mounted_identity(&self.mount)
    }

    fn sample(&mut self) -> Result<Option<VolumeNotice>, VolumeFailure> {
        let bound = self.bound.as_ref().map_err(Clone::clone)?;
        match self.observe() {
            Ok(Some(observed))
                if observed.uuid.eq_ignore_ascii_case(&self.uuid)
                    && observed.identity == *bound =>
            {
                Ok(self.refusal.take().map(|error| {
                    VolumeNotice::Recovered(format!(
                        "{}: access to removable volume {} restored after {error}",
                        crate::process::rfc3339(crate::process::now_ms() / 1000),
                        self.mount.display()
                    ))
                }))
            }
            Ok(Some(_)) => Err(VolumeFailure::Different),
            Ok(None) => Err(VolumeFailure::Absent),
            Err(error) => match error.kind() {
                FailureKind::OperationNotPermitted | FailureKind::PermissionDenied => {
                    self.check_refused_mount(bound, &error)?;
                    Ok(self.note_refusal(error))
                }
                _ => Err(VolumeFailure::from_observation(error)),
            },
        }
    }

    fn check_refused_mount(
        &self,
        bound: &MountIdentity,
        error: &volume::Error,
    ) -> Result<(), VolumeFailure> {
        match self.mounted_identity() {
            Ok(Some(observed)) if observed == *bound => (),
            Ok(Some(_)) => return Err(VolumeFailure::Different),
            Ok(None) => return Err(VolumeFailure::Absent),
            Err(reason) => {
                return Err(VolumeFailure::Refused(
                    error.clone(),
                    format!("the mount table could not be checked: {reason}"),
                ))
            }
        }
        Ok(())
    }

    fn note_refusal(&mut self, error: volume::Error) -> Option<VolumeNotice> {
        if self.refusal.is_some() {
            return None;
        }
        let message = format!(
            "{}: removable volume {}: access was refused ({error}). The same volume is still mounted, so Oxide will keep watching.{}",
            crate::process::rfc3339(crate::process::now_ms() / 1000),
            self.mount.display(),
            access_hint(&error),
        );
        self.refusal = Some(error);
        Some(VolumeNotice::Refused(message))
    }
}

fn access_hint(error: &volume::Error) -> String {
    if error.kind() == FailureKind::OperationNotPermitted {
        format!(" {}", volume::MACOS_ACCESS_HINT)
    } else {
        String::new()
    }
}

fn observe_mount(mount: &Path) -> Result<Option<VolumeSample>, volume::Error> {
    let facts = volume::observe_path(mount)?;
    let uuid = judge_mount_identity(mount, &facts).map_err(volume::Error::other)?;
    Ok(uuid.map(|uuid| VolumeSample {
        uuid,
        identity: MountIdentity {
            device: facts.device,
            filesystem_id: facts.filesystem_id,
        },
    }))
}

struct Stop {
    at: Instant,
    /// The sample below the trigger; `None` when sampling failed.
    reading: Option<u64>,
    /// The removable volume failure kind, when a volume sample failed.
    volume_failure: Option<VolumeFailure>,
    killed: Option<Instant>,
}

pub struct Watchdog {
    source: Source,
    trigger: u64,
    grace: Duration,
    close_bound: Duration,
    next: Instant,
    minimum: Option<u64>,
    stop: Option<Stop>,
}

impl Watchdog {
    pub fn for_pool(payload: &Path) -> Self {
        #[cfg(debug_assertions)]
        if let Some(readings) = std::env::var_os("OXIDE_TEST_WATCHDOG_READINGS") {
            return Self::new(
                Source::Injected(PathBuf::from(readings)),
                GRACE,
                CLOSE_BOUND,
            );
        }
        #[cfg(all(debug_assertions, feature = "test-fixture-pools"))]
        if payload
            .parent()
            .is_some_and(crate::store::fixture_pool_parent)
        {
            return Self::new(Source::Fixture, GRACE, CLOSE_BOUND);
        }
        Self::new(Source::Statfs(payload.to_path_buf()), GRACE, CLOSE_BOUND)
    }

    /// Bind the recorded removable volume before the child starts.
    pub fn for_volume(mount: PathBuf, uuid: String) -> Self {
        let bound = match observe_mount(&mount) {
            Ok(Some(sample)) if !sample.uuid.eq_ignore_ascii_case(&uuid) => {
                Err(VolumeFailure::Different)
            }
            Ok(Some(sample))
                if sample.identity.device.is_empty() || sample.identity.filesystem_id == [0; 2] =>
            {
                Err(VolumeFailure::Unchecked(
                    "the mount reports no device or filesystem ID".to_owned(),
                ))
            }
            Ok(Some(sample)) => Ok(sample.identity),
            Ok(None) => Err(VolumeFailure::Absent),
            Err(error) => Err(VolumeFailure::from_observation(error)),
        };
        Self::volume(mount, uuid, bound)
    }

    /// A removable pool without readable recorded mount information still
    /// gets a watchdog. It stops at the first poll.
    pub fn unbound_volume(payload: &Path, reason: String) -> Self {
        Self::volume(
            payload.to_path_buf(),
            String::new(),
            Err(VolumeFailure::Unchecked(reason)),
        )
    }

    fn volume(mount: PathBuf, uuid: String, bound: Result<MountIdentity, VolumeFailure>) -> Self {
        Self::new(
            Source::Volume(VolumeWatch {
                mount,
                uuid,
                bound,
                refusal: None,
                #[cfg(test)]
                injected: None,
            }),
            GRACE,
            CLOSE_BOUND,
        )
    }

    /// Whether this watchdog supervises a removable volume.
    pub fn removal(&self) -> bool {
        matches!(self.source, Source::Volume(_))
    }

    fn new(source: Source, grace: Duration, close_bound: Duration) -> Self {
        Self {
            source,
            trigger: HOST_RESERVE_BYTES + MARGIN_BYTES,
            grace,
            close_bound,
            next: Instant::now(),
            minimum: None,
            stop: None,
        }
    }

    /// Call on every wait poll for the live group. Samples once per interval
    /// until a stop, then on every poll so the minimum is recorded.
    pub fn poll(&mut self, group: i32) {
        self.poll_with_notice(group, |notice| match notice {
            VolumeNotice::Refused(message) => crate::summary::eprint_warning(&message),
            VolumeNotice::Recovered(message) => crate::summary::eprint_note(&message),
        });
    }

    fn poll_with_notice(&mut self, group: i32, notice: impl FnOnce(VolumeNotice)) {
        let now = Instant::now();
        if self.stop.is_none() && now < self.next {
            return;
        }
        self.next = now + INTERVAL;
        let (reading, volume_failure) = match self.sample(notice) {
            Sampled::VolumeHealthy => return,
            Sampled::Reading(bytes) => (Some(bytes), None),
            Sampled::Failed(failure) => (None, failure),
        };
        if let Some(bytes) = reading {
            self.minimum = Some(self.minimum.map_or(bytes, |minimum| minimum.min(bytes)));
        }
        match &mut self.stop {
            None => {
                if reading.is_none_or(|bytes| bytes < self.trigger) {
                    crate::process::terminate_group(group);
                    self.stop = Some(Stop {
                        at: now,
                        reading,
                        volume_failure,
                        killed: None,
                    });
                }
            }
            Some(stop) => {
                if stop.killed.is_none() && now.duration_since(stop.at) >= self.grace {
                    signal_group(group, libc::SIGKILL);
                    stop.killed = Some(now);
                }
            }
        }
    }

    pub fn stopped(&self) -> bool {
        self.stop.is_some()
    }

    /// KILL was sent and the closure bound has passed.
    pub fn gave_up(&self) -> bool {
        self.stop
            .as_ref()
            .and_then(|stop| stop.killed)
            .is_some_and(|killed| killed.elapsed() >= self.close_bound)
    }

    /// One line for a stop: the trigger, the signals sent, the sampled
    /// minimum, overshoot and latency to `closed` (`None`: not confirmed).
    pub fn report(&self, group: i32, closed: Option<Instant>) -> String {
        let Some(stop) = &self.stop else {
            return String::new();
        };
        let signals = match stop.killed {
            Some(killed) => format!(
                "TERM, then KILL after {} ms",
                killed.duration_since(stop.at).as_millis()
            ),
            None => "TERM".to_owned(),
        };
        let latency = closed.map_or_else(
            || "closure not confirmed".to_owned(),
            |closed| format!("{} ms", closed.duration_since(stop.at).as_millis()),
        );
        if let Source::Volume(volume) = &self.source {
            let mount = volume.mount.display();
            let cause = match stop.volume_failure.as_ref() {
                Some(VolumeFailure::Absent | VolumeFailure::Different) => {
                    format!("{mount} is gone")
                }
                Some(VolumeFailure::Refused(error, reason)) => {
                    format!(
                        "{mount}: access was refused ({error}); {reason}.{}",
                        access_hint(error)
                    )
                }
                Some(VolumeFailure::Unchecked(reason)) => {
                    format!("{mount} could not be checked: {reason}")
                }
                None => unreachable!("a removable volume stop records its failure"),
            };
            return format!(
                "oxide: removable volume {cause}; stopped Cargo group {group}: {signals}, stop latency {latency}"
            );
        }
        let cause = match stop.reading {
            Some(bytes) => format!(
                "pool filesystem available {bytes} bytes fell below the {} byte trigger",
                self.trigger
            ),
            None => format!(
                "pool filesystem space could not be sampled against the {} byte trigger",
                self.trigger
            ),
        };
        let minimum = self
            .minimum
            .map_or_else(|| "unknown".to_owned(), |bytes| bytes.to_string());
        let overshoot = self.minimum.map_or_else(
            || "unknown".to_owned(),
            |bytes| self.trigger.saturating_sub(bytes).to_string(),
        );
        let source = match self.source {
            Source::Statfs(_) | Source::Volume(_) => "",
            #[cfg(all(debug_assertions, feature = "test-fixture-pools"))]
            Source::Fixture => " (fixture pool)",
            #[cfg(debug_assertions)]
            Source::Injected(_) => " (injected test readings)",
        };
        format!(
            "oxide: reserve stop{source}: {cause} ({} GiB reserve + {} GiB margin); Cargo group {group}: {signals}; sampled minimum {minimum} bytes, overshoot past trigger {overshoot} bytes, stop latency {latency}; budget-only pool: best-effort stop, no guarantee against faster writers or other processes",
            HOST_RESERVE_BYTES / GIB,
            MARGIN_BYTES / GIB
        )
    }

    fn sample(&mut self, notice: impl FnOnce(VolumeNotice)) -> Sampled {
        match &mut self.source {
            Source::Statfs(path) => {
                available_bytes(path).map_or(Sampled::Failed(None), Sampled::Reading)
            }
            #[cfg(all(debug_assertions, feature = "test-fixture-pools"))]
            Source::Fixture => Sampled::Reading(HOST_RESERVE_BYTES + MARGIN_BYTES),
            // Once stopped, only the escalation clock matters for a volume.
            Source::Volume(_) if self.stop.is_some() => Sampled::Failed(None),
            Source::Volume(volume) => match volume.sample() {
                Ok(event) => {
                    if let Some(event) = event {
                        notice(event);
                    }
                    Sampled::VolumeHealthy
                }
                Err(error) => Sampled::Failed(Some(error)),
            },
            #[cfg(debug_assertions)]
            Source::Injected(path) => std::fs::read_to_string(path)
                .ok()
                .and_then(|text| text.trim().parse().ok())
                .map_or(Sampled::Failed(None), Sampled::Reading),
        }
    }
}

#[allow(unsafe_code, reason = "Calls libc kill")]
fn signal_group(group: i32, signal: libc::c_int) {
    if group > 1 {
        // SAFETY: a negative PID addresses the process group this command
        // created; TERM and KILL go only to that group.
        unsafe {
            libc::kill(-group, signal);
        }
    }
}

/// Caller-available bytes (`f_bavail`) of the filesystem holding `path`.
pub fn available_bytes(path: &Path) -> Option<u64> {
    let sample = crate::store::statfs(path)?;
    #[cfg(target_os = "macos")]
    let block = u64::from(sample.f_bsize);
    #[cfg(not(target_os = "macos"))]
    let block = u64::try_from(sample.f_frsize)
        .ok()
        .filter(|block| *block > 0)?;
    sample.f_bavail.checked_mul(block)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process;
    use std::process::Command;

    fn scratch(label: &str) -> PathBuf {
        let base = crate::test_fixture::task_scratch_dir();
        let path = base.join(format!("watchdog-{label}-{}", std::process::id()));
        std::fs::create_dir_all(&path).expect("watchdog scratch");
        path
    }

    /// Owned, so a failed assertion below cannot leave `sleep` in the group.
    fn group(script: &str) -> process::OwnedGroup {
        process::OwnedGroup::spawn(Command::new("/bin/sh").args(["-c", script]))
    }

    fn settle(watchdog: &mut Watchdog, group: &mut process::Group) -> Option<Instant> {
        loop {
            watchdog.poll(group.id);
            let _ = group.child.try_wait();
            if process::group_empty(group.id) {
                return Some(Instant::now());
            }
            if watchdog.gave_up() {
                return None;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    const VOLUME_UUID: &str = "11111111-2222-3333-4444-555555555555";
    const OTHER_UUID: &str = "99999999-2222-3333-4444-555555555555";
    const MOUNT: &str = "/Volumes/TestBuilds";

    fn mount_identity() -> MountIdentity {
        MountIdentity {
            device: "/dev/disk12s1".to_owned(),
            filesystem_id: [7, 1],
        }
    }

    fn observed(uuid: &str) -> VolumeSample {
        VolumeSample {
            uuid: uuid.to_owned(),
            identity: mount_identity(),
        }
    }

    fn volume_error(raw: i32) -> volume::Error {
        let error = std::io::Error::from_raw_os_error(raw);
        volume::Error::io(|error| format!("cannot open {MOUNT}: {error}"), &error)
    }

    fn injected_volume_watchdog() -> Watchdog {
        let mut watchdog = Watchdog::volume(
            PathBuf::from(MOUNT),
            VOLUME_UUID.to_owned(),
            Ok(mount_identity()),
        );
        watchdog.grace = Duration::from_millis(100);
        watchdog.close_bound = Duration::from_secs(5);
        watchdog
    }

    fn inject(
        watchdog: &mut Watchdog,
        observation: Result<Option<VolumeSample>, volume::Error>,
        table: Result<Option<MountIdentity>, String>,
    ) {
        let Source::Volume(volume) = &mut watchdog.source else {
            panic!("expected a removable watchdog");
        };
        volume.injected = Some(Box::new(InjectedVolume { observation, table }));
        watchdog.next = Instant::now();
    }

    #[test]
    fn refusal_on_the_same_mount_warns_once_then_recovers_and_keeps_the_child_status() {
        use std::io::Write;
        use std::process::Stdio;

        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", "read -r line; exit 37"])
            .stdin(Stdio::piped());
        let mut child = process::OwnedGroup::spawn(&mut command);
        let mut watchdog = injected_volume_watchdog();
        let mut notices = Vec::new();
        inject(
            &mut watchdog,
            Err(volume_error(libc::EPERM)),
            Ok(Some(mount_identity())),
        );
        watchdog.poll_with_notice(child.id, |notice| notices.push(notice));
        assert!(!watchdog.stopped());
        inject(
            &mut watchdog,
            Err(volume_error(libc::EACCES)),
            Ok(Some(mount_identity())),
        );
        watchdog.poll_with_notice(child.id, |notice| notices.push(notice));
        assert!(!watchdog.stopped());

        for _ in 0..2 {
            inject(
                &mut watchdog,
                Ok(Some(observed(VOLUME_UUID))),
                Err("must not need the table".to_owned()),
            );
            watchdog.poll_with_notice(child.id, |notice| notices.push(notice));
        }
        let [VolumeNotice::Refused(warning), VolumeNotice::Recovered(recovery)] =
            notices.as_slice()
        else {
            panic!("expected one warning and one recovery notice");
        };
        for text in [
            "Z: removable volume",
            "access was refused",
            "Operation not permitted (os error 1)",
            "macOS may be blocking the app that started this command",
            "can clear by itself",
            "System Settings > Privacy & Security",
            "Full Disk Access",
            "Files and Folders > Removable Volumes",
            "log show --info --last 5m --predicate 'process == \"tccd\"'",
        ] {
            assert!(warning.contains(text), "{warning}");
        }
        assert!(
            recovery.contains("Z: access to removable volume"),
            "{recovery}"
        );
        assert!(recovery.contains("restored after"), "{recovery}");
        assert!(
            recovery.contains("Operation not permitted (os error 1)"),
            "{recovery}"
        );

        // A later refusal is a new episode even on the same mount.
        inject(
            &mut watchdog,
            Err(volume_error(libc::EACCES)),
            Ok(Some(mount_identity())),
        );
        watchdog.poll_with_notice(child.id, |notice| notices.push(notice));
        let Some(VolumeNotice::Refused(warning)) = notices.get(2) else {
            panic!("expected a new warning");
        };
        assert!(
            warning.contains("Permission denied (os error 13)"),
            "{warning}"
        );
        assert!(!warning.contains("macOS may be blocking"), "{warning}");
        assert!(!watchdog.stopped());
        child
            .child
            .stdin
            .take()
            .unwrap()
            .write_all(b"continue\n")
            .unwrap();
        let mut budget = process::Stop::new();
        let status = process::wait_leader_watched(&mut child, &mut watchdog, &mut budget)
            .unwrap()
            .expect("the child exited on its own");
        assert_eq!(status.code(), Some(37));
        assert!(!watchdog.stopped());
    }

    #[test]
    fn refusal_stops_when_the_bound_mount_disappears_or_cannot_be_confirmed() {
        let changed_device = MountIdentity {
            device: "/dev/disk15s1".to_owned(),
            ..mount_identity()
        };
        let changed_filesystem = MountIdentity {
            filesystem_id: [7, 2],
            ..mount_identity()
        };
        for (table, reason) in [
            (Ok(None), "is gone"),
            (Ok(Some(changed_device)), "is gone"),
            (Ok(Some(changed_filesystem)), "is gone"),
            (
                Err("injected table error".to_owned()),
                "the mount table could not be checked: injected table error",
            ),
        ] {
            let mut child = group("exec sleep 30");
            let mut watchdog = injected_volume_watchdog();
            inject(
                &mut watchdog,
                Err(volume_error(libc::EACCES)),
                Ok(Some(mount_identity())),
            );
            watchdog.poll_with_notice(child.id, |notice| {
                assert!(matches!(notice, VolumeNotice::Refused(_)));
            });
            assert!(!watchdog.stopped());

            inject(&mut watchdog, Err(volume_error(libc::EACCES)), table);
            watchdog.poll_with_notice(child.id, |_| panic!("the episode already warned"));
            assert!(
                watchdog.stopped(),
                "must stop on the first failed mount check"
            );
            let closed = settle(&mut watchdog, &mut child).expect("the group closed");
            let report = watchdog.report(child.id, Some(closed));
            assert!(report.contains(reason), "{report}");
            assert!(report.contains("TERM"), "{report}");
            if reason != "is gone" {
                assert!(report.contains("access was refused"), "{report}");
                assert!(
                    report.contains("Permission denied (os error 13)"),
                    "{report}"
                );
                assert!(!report.contains("is gone"), "{report}");
                assert!(!report.contains("macOS may be blocking"), "{report}");
            }
        }
    }

    #[test]
    fn absence_replacement_and_other_errors_stop_on_the_first_sample() {
        for (sample, reason) in [
            (Ok(None), "is gone"),
            (Err(volume_error(libc::ENOENT)), "is gone"),
            (Ok(Some(observed(OTHER_UUID))), "is gone"),
            (
                Err(volume_error(libc::EIO)),
                "could not be checked: cannot open",
            ),
        ] {
            let mut child = group("exec sleep 30");
            let mut watchdog = injected_volume_watchdog();
            inject(&mut watchdog, sample, Ok(Some(mount_identity())));
            watchdog.poll_with_notice(child.id, |_| panic!("a non-refusal must not warn"));
            assert!(watchdog.stopped());
            let closed = settle(&mut watchdog, &mut child).expect("the group closed");
            let report = watchdog.report(child.id, Some(closed));
            assert!(report.contains(reason), "{report}");
            assert!(!report.contains("access was refused"), "{report}");
        }
    }

    #[test]
    fn an_initial_permission_failure_stops_without_a_bound_mount() {
        let mut watchdog = Watchdog::volume(
            PathBuf::from(MOUNT),
            VOLUME_UUID.to_owned(),
            Err(VolumeFailure::from_observation(volume_error(libc::EPERM))),
        );
        inject(
            &mut watchdog,
            Err(volume_error(libc::EPERM)),
            Ok(Some(mount_identity())),
        );
        watchdog.poll_with_notice(0, |_| panic!("continuing without a startup binding"));
        assert!(watchdog.stopped());
        let report = watchdog.report(0, None);
        for text in [
            "access was refused",
            "Operation not permitted (os error 1)",
            "no mount identity could be bound",
            "Full Disk Access",
            "log show --info --last 5m --predicate 'process == \"tccd\"'",
        ] {
            assert!(report.contains(text), "{report}");
        }
        assert!(!report.contains("is gone"), "{report}");
    }

    #[test]
    fn statfs_samples_the_scratch_filesystem() {
        let path = scratch("statfs");
        assert!(available_bytes(&path).is_some_and(|bytes| bytes > 0));
        std::fs::remove_dir_all(path).expect("cleanup");
    }

    #[test]
    fn an_absent_removable_volume_stops_at_the_first_poll() {
        let mount = PathBuf::from(format!("/Volumes/oxide-absent-{}", std::process::id()));
        let mut watchdog = Watchdog::for_volume(mount, VOLUME_UUID.to_owned());
        assert!(watchdog.removal() && !watchdog.stopped());
        // Group 0 is never signalled; the stop is recorded.
        watchdog.poll(0);
        assert!(watchdog.stopped());
        let report = watchdog.report(0, None);
        assert!(
            report.contains("is gone") && report.contains("closure not confirmed"),
            "{report}"
        );
        assert!(!Watchdog::for_pool(Path::new("/")).removal());
    }

    #[test]
    fn trigger_is_reserve_plus_margin() {
        let watchdog = Watchdog::for_pool(Path::new("/"));
        assert_eq!(watchdog.trigger, 22 * GIB);
    }

    #[test]
    #[cfg(debug_assertions)]
    fn readings_above_the_trigger_never_stop() {
        let path = scratch("above");
        let readings = path.join("readings");
        std::fs::write(&readings, (23 * GIB).to_string()).expect("reading");
        let mut watchdog = Watchdog::new(
            Source::Injected(readings),
            Duration::from_millis(100),
            Duration::from_millis(500),
        );
        watchdog.poll(-1);
        assert!(!watchdog.stopped());
        std::fs::remove_dir_all(path).expect("cleanup");
    }

    #[test]
    #[cfg(debug_assertions)]
    fn a_failed_sample_stops_the_build() {
        let path = scratch("failed");
        let mut child = group("sleep 30");
        let mut watchdog = Watchdog::new(
            Source::Injected(path.join("missing")),
            Duration::from_millis(100),
            Duration::from_secs(5),
        );
        let closed = settle(&mut watchdog, &mut child);
        assert!(closed.is_some(), "TERM closes a plain sleep");
        assert!(watchdog
            .report(child.id, closed)
            .contains("could not be sampled"));
        std::fs::remove_dir_all(path).expect("cleanup");
    }

    #[test]
    #[cfg(debug_assertions)]
    fn term_then_kill_closes_a_group_that_ignores_term() {
        let path = scratch("kill");
        let readings = path.join("readings");
        std::fs::write(&readings, (22 * GIB - 4096).to_string()).expect("reading");
        let mut child = group("trap '' TERM; sleep 30");
        let mut watchdog = Watchdog::new(
            Source::Injected(readings),
            Duration::from_millis(200),
            Duration::from_secs(5),
        );
        std::thread::sleep(Duration::from_millis(100));
        let closed = settle(&mut watchdog, &mut child);
        assert!(closed.is_some(), "KILL closes the group");
        let report = watchdog.report(child.id, closed);
        assert!(report.contains("TERM, then KILL after"), "{report}");
        assert!(
            report.contains("overshoot past trigger 4096 bytes"),
            "{report}"
        );
        assert!(report.contains("(injected test readings)"), "{report}");
        std::fs::remove_dir_all(path).expect("cleanup");
    }
}
