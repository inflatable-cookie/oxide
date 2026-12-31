//! Targeted trimming of units the slot's record already shows as superseded.
//!
//! The round-robin walk needs many releases to cover a large slot. This pass
//! goes straight to the known surplus instead. The record only chooses where to
//! look: every unit is inspected again, and deletion follows the walk's rules.

use super::{
    is_unit_hash, is_valid_package_name, observe_outputs, open_child_verified_dir,
    open_v2_build_dir, Closeout, Package, SafeDir, WalkBudget, GENERATIONS_TO_KEEP,
};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{CStr, CString};

/// One identity's superseded units, preceded by the units that supersede them.
pub(super) struct Surplus {
    member: String,
    package: String,
    units: Vec<CString>,
    keepers: usize,
}

impl Closeout {
    pub(super) fn trim_backlog(&mut self, build_fd: &SafeDir, budget: &mut WalkBudget) {
        let groups = self.recorded_surplus();
        if groups.is_empty() {
            return;
        }
        // Start one group further on each release, so units that cannot be
        // removed never keep the pass from the rest.
        let offset = usize::try_from(self.sequence).unwrap_or(0) % groups.len();
        for group in groups[offset..].iter().chain(&groups[..offset]) {
            if budget.exhausted() || self.report.pruned_units >= self.max_deletions {
                break;
            }
            self.trim_surplus(build_fd, group, budget);
        }
    }

    pub(super) fn recorded_surplus(&self) -> Vec<Surplus> {
        let mut identities: BTreeMap<_, Vec<_>> = BTreeMap::new();
        for (key, entry) in &self.activity {
            let Some((package, hash)) = key.rsplit_once('/') else {
                continue;
            };
            if let (Some(identity), true) = (&entry.identity, is_unit_hash(hash)) {
                identities
                    .entry((package, identity))
                    .or_default()
                    .push((hash, entry));
            }
        }
        identities
            .into_iter()
            .filter_map(|((path, _), units)| {
                let (member, package) = path.rsplit_once('/')?;
                if !is_valid_package_name(package) {
                    return None;
                }
                let cohorts: BTreeSet<_> = units
                    .iter()
                    .filter_map(|(_, entry)| entry.cohort(self.tracking_since_ms))
                    .collect();
                let newest: Vec<_> = cohorts
                    .into_iter()
                    .rev()
                    .take(GENERATIONS_TO_KEEP)
                    .collect();
                if newest.len() < GENERATIONS_TO_KEEP {
                    return None;
                }
                let cutoff = newest.iter().map(|cohort| cohort.started_ms()).min()?;
                let names = |wanted: &dyn Fn(&super::UnitActivityEntry) -> bool| {
                    units
                        .iter()
                        .filter(|(_, entry)| wanted(entry))
                        .filter_map(|(hash, _)| CString::new(*hash).ok())
                        .collect::<Vec<_>>()
                };
                let superseded = names(&|entry| entry.last_active_ms < cutoff);
                if superseded.is_empty() {
                    return None;
                }
                let mut units = names(&|entry| {
                    entry
                        .cohort(self.tracking_since_ms)
                        .is_some_and(|cohort| newest.contains(&cohort))
                });
                let keepers = units.len();
                units.extend(superseded);
                Some(Surplus {
                    member: member.to_owned(),
                    package: package.to_owned(),
                    units,
                    keepers,
                })
            })
            .collect()
    }

    fn trim_surplus(&mut self, build_fd: &SafeDir, group: &Surplus, budget: &mut WalkBudget) {
        let Some(parent) = open_v2_build_dir(build_fd, &group.member, self.dev, self.euid) else {
            return;
        };
        let Ok(name) = CString::new(group.package.as_str()) else {
            return;
        };
        let Some(fd) = open_child_verified_dir(&parent, &name, self.dev, self.euid) else {
            return;
        };
        let package = Package {
            member: &group.member,
            label: &group.package,
            name,
            parent: &parent,
            fd,
            units: Vec::new(),
        };
        let mut eligible = Vec::new();
        let mut pruned = false;
        for (index, name) in group.units.iter().enumerate() {
            if !budget.take_unit() {
                break;
            }
            // Keepers are observed first: one used in this build moves to the
            // current generation, which can bring an older unit back into the
            // newest two.
            if index >= group.keepers {
                self.confirm_unread(&package, name, budget);
            }
            let position = package.position(name);
            pruned |= self.observe(&package, name, &position, budget, &mut eligible);
        }
        pruned |= self.trim_generations(&package, &eligible, budget);
        if pruned {
            let _ = package.parent.unlink(&package.name, true);
        }
    }

    /// Accept a unit armed by an earlier release. Any read since then,
    /// including one by this build, would have moved an access time past its
    /// file's mtime. Other units wait for the walk to arm them again.
    fn confirm_unread(&mut self, package: &Package, name: &CStr, budget: &mut WalkBudget) {
        let position = package.position(name);
        let key = position.key();
        let Some(mut unit) = self.inspect(package, name, budget) else {
            return;
        };
        if unit.arm_targets.is_empty() {
            return;
        }
        let Some(seen) = observe_outputs(position, &mut unit, self.dev, self.euid, budget) else {
            return;
        };
        if seen.targets.is_empty() {
            self.session.armed_units.insert(key);
        } else {
            let atime = self.session.pre_arm_atime_ms.entry(key).or_default();
            *atime = (*atime).max(seen.observed_atime_ms);
        }
    }
}
