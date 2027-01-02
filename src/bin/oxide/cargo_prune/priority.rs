//! Bounded observation of active packages ahead of the cursor walk.

use super::{
    is_owned_dir, is_owned_regular, is_valid_package_name, open_child_verified_dir,
    open_v2_build_dir, package_unit_names, stat_atime, stat_mtime, Closeout, Package, SafeDir,
    WalkBudget,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::ffi::CString;
use std::path::Path;

pub(super) const MAX_PRIORITY_PACKAGES: usize = super::PRUNE_MAX_DELETIONS;

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PackagePath {
    member: String,
    name: String,
}

impl PackagePath {
    pub(super) fn of(package: &Package<'_>) -> Self {
        Self {
            member: package.member.to_owned(),
            name: package.label.to_owned(),
        }
    }

    fn open(&self, build_fd: &SafeDir, dev: u64, euid: u32) -> Option<(SafeDir, CString, SafeDir)> {
        if !is_valid_package_name(&self.name) {
            return None;
        }
        let parent = open_v2_build_dir(build_fd, &self.member, dev, euid)?;
        let name = CString::new(self.name.as_str()).ok()?;
        let fd = open_child_verified_dir(&parent, &name, dev, euid)?;
        Some((parent, name, fd))
    }
}

pub(super) struct ReadProbe {
    pub(super) unit: CString,
    pub(super) primary: CString,
}

pub(super) fn visit(
    build_fd: &SafeDir,
    dev: u64,
    euid: u32,
    paths: &[PackagePath],
    budget: &mut WalkBudget,
    mut inspect: impl FnMut(&Package<'_>, &mut WalkBudget),
) {
    for path in paths {
        if !budget.take_entry() {
            break;
        }
        let Some((parent, name, fd)) = path.open(build_fd, dev, euid) else {
            continue;
        };
        let mut truncated = false;
        let Some(units) = package_unit_names(&fd, &mut truncated) else {
            continue;
        };
        inspect(
            &Package {
                member: &path.member,
                label: &path.name,
                name,
                parent: &parent,
                fd,
                units,
            },
            budget,
        );
    }
}

impl Closeout {
    pub(super) fn observe_priority_packages(
        &mut self,
        build_dir: &Path,
        build_fd: &SafeDir,
        budget: &mut WalkBudget,
    ) -> Vec<PackagePath> {
        let mut paths =
            budget.with_half(|budget| self.changed_packages(build_dir, build_fd, budget));
        visit(
            build_fd,
            self.dev,
            self.euid,
            &paths,
            budget,
            |package, budget| {
                self.observe_priority_package(package, budget);
            },
        );
        if paths.len() < MAX_PRIORITY_PACKAGES && !budget.exhausted() {
            // Most builds read far more packages than they change. Leave
            // ample room for pruning recorded surplus in other packages.
            let changed: BTreeSet<_> = paths.iter().cloned().collect();
            paths.extend(budget.with_half(|budget| {
                let reads =
                    budget.with_half(|budget| self.read_packages(build_fd, &changed, budget));
                visit(
                    build_fd,
                    self.dev,
                    self.euid,
                    &reads,
                    budget,
                    |package, budget| {
                        self.observe_priority_package(package, budget);
                    },
                );
                reads
            }));
        }
        paths
    }

    fn changed_packages(
        &self,
        build_dir: &Path,
        build_fd: &SafeDir,
        budget: &mut WalkBudget,
    ) -> Vec<PackagePath> {
        let mut changed = Vec::new();
        let mut members = crate::cargo_layout::profile_members(build_dir);
        members.sort_unstable();
        for member in members.iter().take(budget.max_profiles) {
            if budget.exhausted() {
                break;
            }
            let Some(relative) = member.strip_prefix(build_dir).ok().and_then(Path::to_str) else {
                continue;
            };
            let Some(parent) = open_v2_build_dir(build_fd, relative, self.dev, self.euid) else {
                continue;
            };
            let Ok(packages) = parent.names(budget.max_packages + 1) else {
                continue;
            };
            if packages.len() > budget.max_packages {
                continue;
            }
            for name in packages {
                if !budget.take_entry() {
                    break;
                }
                let Ok(label) = name.to_str() else { continue };
                if !is_valid_package_name(label) {
                    continue;
                }
                let Some(mtime) = parent
                    .entry_stat(&name)
                    .ok()
                    .filter(|stat| is_owned_dir(stat, self.dev, self.euid))
                    .and_then(|stat| stat_mtime(&stat))
                    .filter(|&time| self.during_build(time))
                else {
                    continue;
                };
                changed.push((
                    mtime,
                    PackagePath {
                        member: relative.to_owned(),
                        name: label.to_owned(),
                    },
                ));
            }
        }
        // Cargo adds and removes unit directories directly under the
        // package. Prefer the most recent changes when discovery finds
        // more packages than can be observed on this release.
        changed.sort_unstable_by(|a, b| b.cmp(a));
        changed
            .into_iter()
            .take(MAX_PRIORITY_PACKAGES)
            .map(|(_, path)| path)
            .collect()
    }

    fn read_packages(
        &self,
        build_fd: &SafeDir,
        changed: &BTreeSet<PackagePath>,
        budget: &mut WalkBudget,
    ) -> Vec<PackagePath> {
        let mut reads = Vec::new();
        for (path, probes) in &self.session.read_probes {
            if changed.len() + reads.len() == MAX_PRIORITY_PACKAGES || !budget.take_entry() {
                break;
            }
            if changed.contains(path) {
                continue;
            }
            let Some((_, _, package)) = path.open(build_fd, self.dev, self.euid) else {
                continue;
            };
            // File reads need not change the package directory. Recheck the
            // fingerprints reached during preparation before the cursor walk.
            for probe in probes {
                if !budget.take_entry() {
                    break;
                }
                let atime = open_child_verified_dir(&package, &probe.unit, self.dev, self.euid)
                    .and_then(|unit| {
                        open_child_verified_dir(&unit, c"fingerprint", self.dev, self.euid)
                    })
                    .and_then(|fp| fp.entry_stat(&probe.primary).ok())
                    .filter(|stat| is_owned_regular(stat, self.dev, self.euid))
                    .and_then(|stat| stat_atime(&stat));
                if atime.is_some_and(|time| self.observed_read(time, true)) {
                    reads.push(path.clone());
                    break;
                }
            }
        }
        reads
    }

    fn observe_priority_package(&mut self, package: &Package<'_>, budget: &mut WalkBudget) {
        let mut eligible = Vec::new();
        let mut pruned = false;
        // Separate fresh units from the older copies. Stat only the unit
        // directories during this first pass, and reserve time to inspect
        // fingerprints and output trees afterwards.
        let fresh = budget.with_half(|budget| {
            package
                .units
                .iter()
                .take_while(|_| budget.take_entry())
                .filter(|name| {
                    package
                        .fd
                        .entry_stat(name)
                        .ok()
                        .filter(|stat| is_owned_dir(stat, self.dev, self.euid))
                        .and_then(|stat| stat_mtime(&stat))
                        .is_some_and(|time| self.during_build(time))
                })
                .collect::<BTreeSet<_>>()
        });
        let others = package.units.iter().filter(|name| !fresh.contains(name));
        for name in fresh.iter().copied().chain(others) {
            if !budget.take_unit() {
                break;
            }
            let position = package.position(name);
            if !fresh.contains(name) && !self.session.armed_units.contains(&position.key()) {
                self.confirm_unread(package, name, budget);
            }
            pruned |= self.observe(package, name, &position, budget, &mut eligible);
            // Trim in batches so the package can still shrink if its
            // inspection alone would spend the priority share.
            if eligible.len() >= super::UNIT_BATCH_SIZE {
                pruned |= self.trim_generations(package, &eligible, budget);
                eligible.clear();
            }
        }
        pruned |= self.trim_generations(package, &eligible, budget);
        if pruned {
            let _ = package.parent.unlink(&package.name, true);
        }
    }
}
