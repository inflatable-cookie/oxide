# Build storage boundaries

These are the production ownership constraints agreed by Tom on 2026-10-09,
applied to the facilities that remain after the 2026-10-18 retirement. The
shipped user workflow lives in
[workflow](contracts/workflow.md); the retained lease library semantics live in
[local lease](contracts/local-lease.md).

## Storage and ownership

**Barge owns storage mechanics.** The linked library owns volume registration and
identity, declared areas and locations, marked roots, cooperative
shared/exclusive holds, durable selected-output pins, reserve/floor pruning,
idle LRU eviction and marker-checked trash ([adoption
contract](contracts/barge-adoption.md)). Oxide retains Cargo, lease workflow
state, compatibility, freshness, recipes/profiles, output member
links and exec. There is one storage authority. Oxide judges checkout absence and output inactivity, records repair
intent for expired selections, and asks Barge to evict their roots.
Short slot accounting and recovery operations can fence a verified root's
Barge lock inode. Writers take their owning holds through Barge.

**Barge resolves and executes remote runs.** Oxide builds the request (source
tree, command, allowlisted environment and budgets) and maps the result to its
exit code and record ([platform runs](contracts/workflow.md#platform-runs)).
Machines and targets are Barge's. A remote placement leases only a Barge
machine slot.

A compatible idle slot retains its root path and bytes. The command carries
its exclusive Barge hold through Oxide's actual child-launch route. Selected output roots
carry durable pins independently of running holds. Children closing inherited
descriptors and unrelated unheld writers are outside this cooperative guarantee.
Normal command exit, timeout and process-group handling remain product behavior,
not a storage custody certificate.

Only positively absent volumes use a warned fallback. Wrong or unreadable
volume identities refuse; space pressure never silently switches volumes.
A device number is only a mount-session fact, so output-root identity on a
removable volume is its volume UUID plus inode after a remount.
Legacy root import validates Oxide ownership before `Area::adopt_root`; an
unknown or still-held legacy generation remains retained. Evicted roots get
fresh successor IDs and paths, never blind adoption of an unmarked stray.

Exact-run final binaries, logs, QA receipts and evidence remain independently
owned and preserved. Cargo intermediates are internal and may contain test
executables; separating output directories alone cannot prove isolation. Cache
reuse never counts as validation success.

On macOS and Linux the [session broker](contracts/session-broker.md) lets nested commands
use their parent's host permit. Each nested command holds its own exclusive
slot. Host admission counts the parent's permit once while the nested command
holds a private, locked permit marker beside its own record lock. An idle
`exec` keeps its record and slot locks and has no host permit. Its broker
takes a separate permit lock through normal host admission and holds it while
at least one nested build has a grant. A crashed holder's exemption marker
unlocks, so its unsettled record counts conservatively until recovery. The
control document is unchanged.

The admission lock serializes slot eligibility and control publication. Ticket
liveness, the host-permit census, slot selection and Barge preparation run
outside it. The claim verifies the observed control files and checks one
kernel notification queue for changes to the observed permit marks. It also
rechecks FIFO and the selected record locks. Crash recovery keeps the record lock across
the journal, volume flush and ledger recovery. Admission is held only to
publish the control changes. The pool lock covers the comparison of the checked
ledger generation, the control claim and each ledger rename. A claim that already holds
the pool lock probes admission once and releases the pool lock on contention,
so it cannot block an announced return.
Slot readiness, checkout custody, the removable clean barrier, output
initialization, removable drive selection and cross-pool slot retirement
release the internal gate when the removable gate is busy, then retry both in
order.
Slot return announces itself
with a shared flock on the pool's release priority file. It settles its own
ledger row first, without scanning or reconciling other slots and without
admission, then takes admission once to publish its origin, flush outcome and
idle record together. New front-door
contenders take a brief exclusive probe there across their nonblocking
admission attempt, so an announced return can take the writer lock next.
The kernel clears the announcement on process exit. See
[admission waiting](contracts/workflow.md#slots-and-admission).

A disk sync can take minutes on a busy device, so per-command control and ledger
writes never sync while holding the admission or pool lock (oxide#538):

1. Write and sync a temporary file with both locks free.
2. Take the lock. If another writer has replaced the file since it was read,
   discard the temporary file and start again from the newer one.
3. Rename, unlock, then sync the directory.

The caller reports success, and drops the record lock and Barge hold that fence
its slot, only after the last sync. A write that depends on another waits for it
to be durable: the claim before the ledger grant, the ledger release before the
idle record, and the eviction record before its ledger row goes. The
[sync contract](contracts/local-lease.md#disk-syncs-and-locks) lists the rare
writes that still sync under a lock.

Prepare only requested components lazily. No eager copying of all targets and
no full-copy fallback. Evict idle slots only, within explicit budgets; occupied
space and actual disk writes must be measured separately.

## Current facilities

- The root library keeps the same-user pool, ledger, lease and recovery state
  `oxide` uses over budget-only directory and removable-volume pools; the
  storage mechanics beneath them are Barge's. There is no background storage
  service or project adapter. The
  standalone lease CLI and the APFS sparse-image backing are retired
  (oxide#102); Nucleus keeps its installed copy until its owner switches.
  UID trust permits a cooperative caller's explicit writer-closed release;
  TTL or holder loss alone does not establish closure.
- Oxide applies its development profile recipes per Cargo invocation.

## Retained-surface register

These surfaces were deliberately kept in the 2026-12-04 red-pen pass:

- `oxide outputs cancel-reservation` lets an operator discard an unused
  checkout reservation so the next build reserves afresh.
- `--no-dep-debug` keeps workspace debug locations while reducing dependency
  debug information in the quick profile.
- Legacy whole-target output links remain supported provisionally until existing
  checkouts, including Acowtancy, migrate to profile member links.
- Direct `oxide --platform` places builds and verification through Barge.
  Remote runs invoke in-slot Oxide. The workflow contract covers returned
  artifacts.

## Storage invariants

1. **Soft budgets, no artificial ceiling.** Tom's 2026-10-20 ruling replaced
   the earlier hard-ceiling invariant: a hard cap broke large builds and
   caused churn ([vision](vision.md#product-workflow-direction)). A pool's
   budget is a soft admission figure with whole-idle-slot eviction; nothing
   stops a running build for passing it. Real free-space safety comes from
   the host-reserve watchdog and the filesystem itself; a registered
   removable volume's own capacity is its only hard limit. No pool claims a
   hard bound.
2. **Exclusive use.** A lease names one Barge root generation and carries its
   exclusive hold throughout use. A competing hold refuses.
3. **Conservative recovery.** Current generations recover under cooperative
   Barge holds. A newly created lock proves nothing about a legacy writer
   that never held it; uncertain legacy generations remain retained.
4. **Finite capacity.** Admission respects the soft budget, evicts measured
   idle slots only on real observed bytes (never on a guessed size), reserves
   soft-budget headroom for unmeasured slots while resuming bounded sizing
   walks across admissions, and refuses with actionable detail when only held,
   pinned, or unmeasured slots remain or when ownership cannot be established.
   Capacity pressure produces an actionable refusal and inventory; never delete
   active or uncertain storage or consumer-retained evidence to make room.
5. **Private test outputs.** Local leased test runs with Oxide-managed
   placement keep `CARGO_TARGET_DIR` in the held slot. Commands that publish
   final outputs for a checkout use its shared target and output links.
   Requested tests still execute and their results remain bound to their run.
6. **Freshness before reuse.** Cargo remains responsible for unit invalidation.
   Oxide must establish compatible inputs and path identity before reuse; it
   must not rewrite Cargo fingerprints or infer a hit from file counts.

Tom's ruling, 2026-10-09: treat 20 GiB host free space as a monitored
start/abort threshold, not a guarantee against other host writers. Refuse a
start when measured free space is below the threshold or unknown; monitor
during execution and abort/report on a detected breach or unavailable
measurement. This ruling does not authorize volume creation or change
uncertain lease release. If write attribution is unavailable, record it as
unavailable; occupied-space deltas are not disk-write counts or SSD lifetime.

## Cargo boundary

Cargo's `build.build-dir` / `CARGO_BUILD_BUILD_DIR` is stable starting in Rust
1.91 and is separate from `target-dir`. It is the smallest useful mechanism:
direct Cargo to an Oxide-owned intermediate directory and let Cargo retain its
own unit invalidation. It supplies no ownership, lease, budget or run-evidence
semantics, and test binaries land in the build directory. Do not blindly adopt
sccache: Acow's measured trial rejected it. Oxide is not a second Cargo
fingerprint engine, eager directory copier or full-copy fallback.

Retire or replace the redirection only when a supported Cargo release supplies
the needed cross-workspace unit reuse and lifecycle behavior for the selected
workflows, and controlled tests show the same ownership, path correctness,
capacity and evidence guarantees. Reassess at each supported Cargo upgrade;
roadmap acceptance alone is not a trigger.

Nucleus Contract 002 prohibits mutable target sharing; Frozen Contract 010
remains unchanged. Queue and Nucleus own task admission, scheduling, host
execution, source and run identities, settlement, retention and artifact
capture. Effigy remains language-neutral. Oxide's command front door is an
explicit opt-in design; local lease use does not install a service, create a
default pool, modify a consumer or inspect live project state.

Cross-worktree source freshness, compiler path embedding, process containment
and capacity remain proof obligations. The retained findings, including the
narrow reviewed #064 ordinary-Cargo cross-path result, are in
[qualification findings](qualification-readiness.md). No general cross-path
correctness, real-project benefit or production capacity policy is
established.

## Existing facilities and source context

These sources inform qualification; they are not Oxide implementation or portability proof:

- Acow [QA speed](../../../acowtancy/docs/knowledge/operations/267-qa-speed.md) and [Rust target seeder](../../../acowtancy/scripts/tasks/rust-target-seed.ts): eager Farmyard/Desktop/Silo clone-copy preparation with full-copy fallback. Desktop storage is unnecessary for root QA. This approach is not the proposed Oxide policy.
- Nucleus [fresh sibling checkouts](../../../nucleus/docs/knowledge/specs/028-fresh-sibling-checkouts.md) defers sibling build-cache sharing. Shared CARGO_HOME download sources and [guarded output cleanup](../../../paseo-northstar-queue/server/worktree-cleanup.ts) are potential integration context, not slot managers.
- Nucleus [core requirements](../../../nucleus/docs/knowledge/contracts/002-core-requirements.md) owns task isolation and build-write requirements.
- Effigy task-result fingerprint caches and container cache lifecycle are not a central Rust slot facility.

Existing Nucleus integration preparation, backup root locking/crash reconciliation, retention cleanup, managed Git worktrees and smaller debug artifacts have their own owners. Consult their Queue records when authorized coordination is needed; do not duplicate their authority or rewrite their work from Oxide.
