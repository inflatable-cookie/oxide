//! Clean and checkout barriers, checkout custody and the reentrant admission
//! publication guard.
//!
//! A clean barrier excludes every command of one checkout in both pools; a
//! record lock excludes every other command from one record. The custody
//! verdict is the conservative half: unknown writers are reported as unknown,
//! never as clear.

use super::{
    fenced_state, Backend, Clean, Gate, Phase, State, Store, MAX_TICKETS, WRITER_GENERATION,
};
use crate::identity;
use crate::process;
use oxide_storage::timing;
use std::fs::{self, File};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::Instant;

use super::admission::{Wait, WaitAccounting, WAIT_POLL};
#[cfg(test)]
use super::control_io::lock_named_admission;
use super::control_io::{
    ensure_private_dir, file_still_current, flock_shared_nonblocking, lock_admission, observe_lock,
    open_admission_file, open_control_directory, private_file, probe_lock,
    publish_writer_generation, read_control_state_if_present, try_admission, Probe,
};
use super::recovery::{boot_session, closed_by_boot};

/// Exclusive clean of one checkout: no command for it holds or takes a slot
/// until [`Store::finish_clean`].
pub struct CleanGuard {
    id: u64,
    lock: File,
}

impl CleanGuard {
    /// Let the next spawned child inherit the clean lock, so the barrier
    /// holds until that child and everything sharing the descriptor ends.
    #[allow(unsafe_code, reason = "Calls libc fcntl")]
    pub fn share_with_children(&self) -> Result<(), String> {
        // SAFETY: the descriptor is open; F_SETFD with 0 only clears
        // FD_CLOEXEC on it.
        if unsafe { libc::fcntl(self.lock.as_raw_fd(), libc::F_SETFD, 0) } == 0 {
            Ok(())
        } else {
            Err(format!(
                "cannot share the clean lock with Cargo: {}",
                std::io::Error::last_os_error()
            ))
        }
    }
}

pub enum Cleaning {
    Guard(CleanGuard),
    Interrupted(i32),
}

/// One locked attempt at the clean barrier.
enum CleanAttempt {
    Acquired(CleanGuard),
    Waiting,
    /// The control state moved, or a crashed command was just settled.
    Again,
}

/// What a checkout's cooperative custody allows; see
/// [`Store::checkout_custody`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CheckoutCustody {
    /// No command may be writing and no unknown writer custody remains.
    Clear,
    /// A command in this checkout may be running Cargo now.
    Writers,
    /// A lost slot's writers were never positively closed. Nothing may be
    /// relinked or cleaned through this checkout until that is resolved.
    Unknown(String),
}

/// Cooperative custody for one checkout across parsed pool states: an active
/// record in either pool counts as a writer, and a retired slot whose lost
/// writers were never positively closed — and whose holder predates no boot
/// boundary — is unknown custody, not activity. Shared by
/// [`Store::checkout_custody`] and the fresh per-row custody witness
/// (oxide#235) so both classify records identically. The pool labels appear
/// verbatim in unknown-custody reasons.
pub(super) fn custody_verdict(
    pools: &[(Option<&State>, &str, Option<u64>)],
    checkout: &Path,
    boot: Option<u64>,
) -> CheckoutCustody {
    let mut writers = false;
    // Record IDs are per pool, so the caller's own ID is exempt only in
    // its own pool's state; an equal ID in the other pool is another command.
    for (state, pool, exempt) in pools {
        let Some(state) = state else { continue };
        for record in &state.records {
            if record.checkout.as_deref() != Some(checkout) || Some(record.id) == *exempt {
                continue;
            }
            if record.phase == Phase::Retired {
                if let Some(lost) = record.lost.as_ref() {
                    // A restart closed a quarantined record whose holder
                    // predates this boot session; its slot is released and
                    // deleted whole at the next admission.
                    let unclosed = lost
                        .unclosed
                        .as_deref()
                        .filter(|_| !closed_by_boot(record, boot));
                    if let Some(why) = unclosed {
                        return CheckoutCustody::Unknown(format!(
                            "slot {} in the {pool} pool is lost with writers that were never confirmed closed ({why})",
                            lost.slot_id
                        ));
                    }
                }
                continue;
            }
            if matches!(record.phase, Phase::Spawning | Phase::Running) {
                writers = true;
            }
        }
    }
    if writers {
        CheckoutCustody::Writers
    } else {
        CheckoutCustody::Clear
    }
}

/// The internal pool's admission lock, made reentrant for this thread so an
/// owned-output publication can update its registry and its receipt inside one
/// critical section without taking the same lock twice (oxide#129). Nested
/// acquisition only succeeds on the thread that already holds it.
pub(crate) struct PublicationGuard {
    control: PathBuf,
    nested: bool,
    _file: Option<timing::AdmissionLock>,
}

thread_local! {
    pub(super) static HELD_PUBLICATION: std::cell::RefCell<Vec<PathBuf>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Publish this writer's generation as [`publication_guard`] does, then let
/// admission go. The output registry's own lock serialises registry and
/// receipt writes, so their disk syncs need not hold up every command
/// (oxide#538). A caller that already holds the guard keeps it.
pub(crate) fn fence_output_writer(control: &Path) -> Result<(), String> {
    publication_guard(control).map(drop)
}

pub(crate) fn publication_guard(control: &Path) -> Result<PublicationGuard, String> {
    let already = HELD_PUBLICATION.with(|held| held.borrow().iter().any(|path| path == control));
    if already {
        return Ok(PublicationGuard {
            control: control.to_path_buf(),
            nested: true,
            _file: None,
        });
    }
    let file = lock_admission(control)?;
    publish_writer_generation(control)?;
    HELD_PUBLICATION.with(|held| held.borrow_mut().push(control.to_path_buf()));
    Ok(PublicationGuard {
        control: control.to_path_buf(),
        nested: false,
        _file: Some(file),
    })
}

/// Internal and removable publication guards held together, internal first,
/// without retaining the internal gate while waiting for the removable gate
/// (oxide#528).
pub(crate) struct PairedPublicationGuards {
    _removable: Option<PublicationGuard>,
    _internal: PublicationGuard,
}

pub(crate) fn paired_publication_guards(
    internal: &Path,
    removable: &Path,
) -> Result<PairedPublicationGuards, String> {
    let internal_held =
        HELD_PUBLICATION.with(|held| held.borrow().iter().any(|path| path == internal));
    let removable_held =
        HELD_PUBLICATION.with(|held| held.borrow().iter().any(|path| path == removable));
    if internal_held || removable_held || open_control_directory(removable)?.is_none() {
        let internal_guard = publication_guard(internal)?;
        let removable_guard = if open_control_directory(removable)?.is_some() {
            Some(publication_guard(removable)?)
        } else {
            None
        };
        return Ok(PairedPublicationGuards {
            _removable: removable_guard,
            _internal: internal_guard,
        });
    }
    let mut acquired = None;
    crate::budget::lock_with("admission", || {
        let internal_file = open_admission_file(internal)?
            .ok_or_else(|| format!("{} does not exist", internal.display()))?;
        let Some(internal_lock) = try_admission(internal, internal_file)? else {
            return Ok(false);
        };
        let removable_lock = if open_control_directory(removable)?.is_some() {
            let removable_file = open_admission_file(removable)?
                .ok_or_else(|| format!("{} does not exist", removable.display()))?;
            let Some(lock) = try_admission(removable, removable_file)? else {
                // Dropping `internal_lock` releases the internal gate before
                // retrying, so a busy removable gate cannot stall internal.
                return Ok(false);
            };
            Some(lock)
        } else {
            None
        };
        publish_writer_generation(internal)?;
        if removable_lock.is_some() {
            publish_writer_generation(removable)?;
        }
        acquired = Some((internal_lock, removable_lock));
        Ok(true)
    })?;
    let (internal_lock, removable_lock) =
        acquired.expect("a successful paired publication attempt holds internal");
    HELD_PUBLICATION.with(|held| {
        let mut held = held.borrow_mut();
        held.push(internal.to_path_buf());
        if removable_lock.is_some() {
            held.push(removable.to_path_buf());
        }
    });
    Ok(PairedPublicationGuards {
        _removable: removable_lock.map(|lock| PublicationGuard {
            control: removable.to_path_buf(),
            nested: false,
            _file: Some(lock),
        }),
        _internal: PublicationGuard {
            control: internal.to_path_buf(),
            nested: false,
            _file: Some(internal_lock),
        },
    })
}

impl Drop for PublicationGuard {
    fn drop(&mut self) {
        if self.nested {
            return;
        }
        HELD_PUBLICATION.with(|held| {
            let mut held = held.borrow_mut();
            if let Some(index) = held.iter().rposition(|path| path == &self.control) {
                held.remove(index);
            }
        });
    }
}

impl Store {
    /// A per-checkout binding mutex: not state-dependent, so two commands can
    /// never wait on each other through it. It serialises only the short
    /// window in which a command validates or replaces its checkout's owned
    /// output link and starts Cargo. The file lives in the internal pool's
    /// control directory, so both pools share it.
    pub fn lock_binding(&self, checkout: &Path) -> Result<File, String> {
        let directory = self.owner_control().join("bindings");
        ensure_private_dir(&directory)?;
        let file = private_file(&binding_path(&directory, checkout), true)?
            .ok_or("the checkout binding lock is missing")?;
        crate::budget::lock(&file, "checkout binding")?;
        Ok(file)
    }

    /// Maintenance yields to a checkout that is binding or changing outputs.
    pub(crate) fn try_lock_binding(&self, checkout: &Path) -> Result<Option<File>, String> {
        let directory = self.owner_control().join("bindings");
        ensure_private_dir(&directory)?;
        match probe_lock(&binding_path(&directory, checkout), true)? {
            Probe::Free(file) => Ok(Some(file)),
            Probe::Held => Ok(None),
            Probe::Missing => Err("the checkout binding lock is missing".to_owned()),
        }
    }

    /// A build plans its output destination before it takes a slot. Protect
    /// that gap from expiry without serializing concurrent builds.
    pub(crate) fn lock_output_use(&self, checkout: &Path) -> Result<File, String> {
        let directory = self.owner_control().join("bindings");
        ensure_private_dir(&directory)?;
        let path = binding_path(&directory, checkout).with_extension("outputs-use.lock");
        let file = private_file(&path, true)?.ok_or("the output-use lock is missing")?;
        crate::budget::lock_with("checkout output expiry", || flock_shared_nonblocking(&file))?;
        Ok(file)
    }

    pub(crate) fn try_lock_output_expiry(&self, checkout: &Path) -> Result<Option<File>, String> {
        let directory = self.owner_control().join("bindings");
        ensure_private_dir(&directory)?;
        let path = binding_path(&directory, checkout).with_extension("outputs-use.lock");
        match probe_lock(&path, true)? {
            Probe::Free(file) => Ok(Some(file)),
            Probe::Held => Ok(None),
            Probe::Missing => Err("the output-use lock is missing".to_owned()),
        }
    }

    /// With the binding mutex held, starting commands and output transitions
    /// cannot write. Check both recorded states for writers already started,
    /// unknown custody, and clean children that may have outlived their parent.
    /// This reads the atomically published states without an admission lock.
    pub(crate) fn output_expiry_is_quiet(&self, checkout: &Path) -> Result<bool, String> {
        let control = self.owner_control();
        let removable = crate::removable::removable_control(control);
        let internal = read_control_state_if_present(control)?;
        let other = read_control_state_if_present(&removable)?;
        if [&internal, &other]
            .into_iter()
            .flatten()
            .any(|state| state.cleans.iter().any(|clean| clean.checkout == checkout))
        {
            return Ok(false);
        }
        Ok(custody_verdict(
            &[
                (internal.as_ref(), "internal", None),
                (other.as_ref(), "removable", None),
            ],
            checkout,
            boot_session(),
        ) == CheckoutCustody::Clear)
    }

    /// One checkout's cooperative custody for an output transition or a clean.
    /// A command that may be writing counts while it is spawning or running; a
    /// record that has not started Cargo cannot write through the link and
    /// binds again after a transition. A retired slot whose lost writers were
    /// never positively closed is unknown custody, not activity: it blocks
    /// every relink and clean until it is resolved.
    pub fn checkout_custody(&self, checkout: &Path, own: u64) -> Result<CheckoutCustody, String> {
        let _admission = self.admission_gates()?;
        self.fence_admission_state()?;
        let own_state = read_control_state_if_present(&self.control)?;
        // A sibling with no state file has no records; any failure to read or
        // parse one is unknown custody, never "clear".
        let other_state = match self.checked_sibling_state() {
            Ok(state) => state,
            Err(reason) => return Ok(CheckoutCustody::Unknown(reason)),
        };
        let boot = boot_session();
        let pools = [
            (own_state.as_ref(), "this", Some(own)),
            (other_state.as_ref(), "the other", None),
        ];
        Ok(custody_verdict(&pools, checkout, boot))
    }

    /// The sibling pool's admission lock, when this store is the removable
    /// one. Always internal first, as slot attempts and cleans do.
    #[cfg(test)]
    pub(super) fn sibling_admission(&self) -> Result<Option<timing::AdmissionLock>, String> {
        let Some(sibling) = self.sibling.as_ref().filter(|sibling| sibling.barrier) else {
            return Ok(None);
        };
        Ok(Some(lock_named_admission(
            &sibling.control,
            "internal admission",
        )?))
    }

    /// The internal pool's admission lock, for the removable store's slot
    /// attempts, plus whether a live internal clean covers `checkout`. A
    /// clean mark counts while its lock is held or its Cargo group lives.
    #[cfg(test)]
    pub(super) fn sibling_barrier(
        &self,
        checkout: &Path,
    ) -> Result<(Option<timing::AdmissionLock>, bool), String> {
        let admission = self.sibling_admission()?;
        Ok((admission, self.sibling_cleaning(checkout)?))
    }

    /// The caller holds the sibling admission lock when this store uses it.
    #[cfg(test)]
    pub(super) fn sibling_cleaning(&self, checkout: &Path) -> Result<bool, String> {
        let Some(sibling) = self.sibling.as_ref().filter(|sibling| sibling.barrier) else {
            return Ok(false);
        };
        self.checked_sibling_state()?
            .as_ref()
            .map_or(Ok(false), |state| {
                self.view(&sibling.control).clean_live(state, checkout)
            })
    }

    pub(super) fn clean_live(&self, state: &State, checkout: &Path) -> Result<bool, String> {
        for clean in state
            .cleans
            .iter()
            .filter(|clean| clean.checkout == checkout)
        {
            if Self::clean_mark_live(&self.ticket_path(clean.id), clean)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub(super) fn clean_mark_live(path: &Path, clean: &Clean) -> Result<bool, String> {
        Ok(match observe_lock(path)? {
            Probe::Held => true,
            Probe::Free(_) => clean
                .process_group
                .is_some_and(|group| !process::group_empty(group)),
            Probe::Missing => false,
        })
    }

    /// Wait until no live or unsettled command for this checkout holds a
    /// record, then mark the checkout as cleaning. Ctrl-C while waiting
    /// cancels.
    pub fn begin_clean(
        &self,
        checkout: &Path,
        waits: &mut WaitAccounting,
    ) -> Result<Cleaning, String> {
        self.begin_clean_recovering(checkout, waits)
    }

    pub(super) fn begin_clean_recovering(
        &self,
        checkout: &Path,
        waits: &mut WaitAccounting,
    ) -> Result<Cleaning, String> {
        self.ensure_control()?;
        loop {
            if let Some(signal) = process::received_signal() {
                waits.stop(Instant::now());
                return Ok(Cleaning::Interrupted(signal));
            }
            let attempt = self.try_clean(checkout);
            match attempt {
                Err(error) => {
                    waits.stop(Instant::now());
                    return Err(error);
                }
                Ok(CleanAttempt::Acquired(guard)) => {
                    waits.stop(Instant::now());
                    waits.print_completion("clean barrier acquired");
                    return Ok(Cleaning::Guard(guard));
                }
                Ok(CleanAttempt::Again) => {}
                Ok(CleanAttempt::Waiting) => {
                    waits.observe_with_reason(
                        &Wait::Clean,
                        Instant::now(),
                        "active oxide commands in this checkout",
                    );
                    std::thread::sleep(WAIT_POLL);
                }
            }
        }
    }

    /// One attempt at the clean mark. Recovery, the census and the staged
    /// write run with admission free; the gates cover the recheck and the
    /// rename.
    fn try_clean(&self, checkout: &Path) -> Result<CleanAttempt, String> {
        let (mut state, stamp) = self.stamped_writer_state()?;
        // Dead commands' slots are settled first. On a removable pool that
        // flushes the volume, so only this checkout's active records start it.
        // Once started, it checks every active record in the pool.
        let recoverable = state.records.iter().any(|record| {
            record.active()
                && (self.backend == Backend::DirectoryBudget
                    || record.checkout.as_deref() == Some(checkout))
        });
        if recoverable && self.recover_for_slot(&state, stamp.as_ref())? {
            return Ok(CleanAttempt::Again);
        }
        let dead = self.prepare_dead_waiters(&mut state)?;
        let sibling = self.sibling_snapshot()?;
        let works_here = |state: &State| {
            state
                .records
                .iter()
                .any(|record| record.checkout.as_deref() == Some(checkout) && record.active())
        };
        let busy = state.cleans.iter().any(|clean| clean.checkout == checkout)
            || works_here(&state)
            || sibling
                .as_ref()
                .is_some_and(|sibling| works_here(&sibling.state));
        if busy && dead.is_empty() {
            return Ok(CleanAttempt::Waiting);
        }
        let mark = if busy {
            None
        } else {
            if state.cleans.len() >= MAX_TICKETS {
                return Err(format!("too many concurrent oxide cleans ({MAX_TICKETS})"));
            }
            let id = state.take_id()?;
            state.cleans.push(Clean {
                id,
                checkout: checkout.to_path_buf(),
                process_group: None,
            });
            Some(id)
        };
        let staged = self.stage_state(&fenced_state(state, WRITER_GENERATION)?)?;
        // A removable store's barrier covers both pools, so it takes the
        // internal admission lock first, the same order slot attempts use.
        let gates = self.admission_gates()?;
        let sibling_current = sibling
            .as_ref()
            .map_or(Ok(true), super::admission::SiblingSnapshot::still_current)?;
        if !sibling_current
            || !file_still_current(stamp.as_ref(), &self.control.join("state.json"))?
        {
            return Ok(CleanAttempt::Again);
        }
        let guard = match mark {
            Some(id) => {
                let Probe::Free(lock) = probe_lock(&self.ticket_path(id), true)? else {
                    return Err("a new Oxide clean lock is unexpectedly held".to_owned());
                };
                Some(CleanGuard { id, lock })
            }
            None => None,
        };
        let published = Self::publish_staged_state(staged)?;
        drop(gates);
        Self::sync_published(published)?;
        self.remove_dead_waiter_files(dead);
        Ok(guard.map_or(CleanAttempt::Waiting, CleanAttempt::Acquired))
    }

    /// Record the `cargo clean` process group for crash checks.
    pub fn clean_running(&self, guard: &CleanGuard, group: i32) -> Result<(), String> {
        self.publish_update(
            Gate::Ordinary,
            |state| {
                if let Some(clean) = state.cleans.iter_mut().find(|clean| clean.id == guard.id) {
                    clean.process_group = Some(group);
                }
                Ok(())
            },
            |()| Ok(None),
        )
    }

    /// Drop this checkout's slot affinity and end the clean. Slots stay intact.
    #[allow(
        clippy::needless_pass_by_value,
        reason = "Finishing consumes the guard and releases its locks at return"
    )]
    pub fn finish_clean(&self, guard: CleanGuard, checkout: &Path) -> Result<usize, String> {
        let detached = self.publish_update(
            Gate::Ordinary,
            |state| {
                let mut detached = 0;
                for record in &mut state.records {
                    if record.checkout.as_deref() == Some(checkout)
                        && matches!(record.phase, Phase::Idle | Phase::Retired)
                    {
                        record.checkout = None;
                        detached += 1;
                    }
                }
                state.cleans.retain(|clean| clean.id != guard.id);
                Ok(detached)
            },
            |_| Ok(None),
        )?;
        let _ = fs::remove_file(self.ticket_path(guard.id));
        Ok(detached)
    }

    /// End a refused or failed clean without touching affinity.
    #[allow(
        clippy::needless_pass_by_value,
        reason = "Abandoning consumes the guard and releases its locks at return"
    )]
    pub fn abandon_clean(&self, guard: CleanGuard) -> Result<(), String> {
        self.publish_update(
            Gate::Ordinary,
            |state| {
                state.cleans.retain(|clean| clean.id != guard.id);
                Ok(())
            },
            |()| Ok(None),
        )?;
        let _ = fs::remove_file(self.ticket_path(guard.id));
        Ok(())
    }
}

fn binding_path(directory: &Path, checkout: &Path) -> PathBuf {
    let id = identity::digest(&checkout.to_string_lossy());
    directory.join(format!("{id}.lock"))
}
