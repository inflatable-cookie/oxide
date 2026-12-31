# Local lease library

This contract owns the semantics of the retained local lease library. Oxide
keeps Rust workflow state in `oxide_storage::lease::managed`: slots, compatibility
keys, generations, affinity, ranks, lease tokens and front-door control records.
Barge stores the physical layer beneath it: locations, marked roots, holds, pins,
pressure pruning and marker-checked trash. The [barge adoption contract](barge-adoption.md)
owns that boundary and the transition rules.

The standalone `oxide-storage-lease` CLI and its APFS image backend were retired
in oxide#102. Its installed copy and history are outside this repository.

## Pools and callers

The library supports `directory-budget-v1` and `apfs-volume-v1` pools. Older image
formats refuse before any write. The `oxide` front door supplies Cargo identity,
profile, checkout, budget and registered-volume policy.

Directory-pool recovery probes Barge's hold and then takes a retried hold
only for a potentially abandoned root. Compatible-slot selection
retries its first contested candidate, then skips roots observed held in a
listing; a listing refusal keeps recovery conservative and selection uses one
hold attempt per later candidate after the first bounded retry. A transiently held snapshot may skip a free later candidate
until the next attempt. These metadata-only listings do not walk slot payloads.
Capacity decisions take a fresh listing: Barge pins and holds can change after
the recovery snapshot, and deferred eviction must not rely on stale protection.

Each successful lease returns the Barge root hold. The caller must keep it for the
whole use. An independent replay by the same holder is refused rather than
granted without a hold.

A pool has owner-only control state, its Rust lease ledger and a private Barge
account. Compatible idle reuse keeps both root path and bytes. A new generation,
after retirement or eviction, gets a fresh ID and path. An unrecorded stray at an
old path never becomes its successor.

The pool lock is a close-on-exec flock on the existing `lock` file. Oxide opens
it with `O_NONBLOCK` to avoid stalling if a FIFO replaces the path before the
descriptor checks. After acquiring the lock, Oxide records its PID, operation
phase, acquisition time and embedded binary pin when available, then clears
the record before unlocking. Wait notices and timeouts read this bounded,
advisory record. A vanished PID makes the record stale and the current holder
unknown. Empty, unreadable or malformed records also leave the holder unknown.
Older binaries can keep using the same lock. The record needs no disk flush
and carries no admission or recovery authority.

Two callers opening or creating the same new pool tolerate each other. An
exclusive advisory lock in the account state directory, keyed by the
normalized pool path, is held from before directory or leaf creation through
config and ledger initialization. An opener that would admit the pool or sees
a transient scratch binding/config refusal waits on an active lock before
judging or creating, then opens the completed pool; a dead creator releases
the lock immediately, so an abandoned incomplete pool still refuses promptly.
Refusals that cannot be an active creator (an absent volume, unsafe path, or
missing creation opt-in) are decided before taking or creating the lock.
Within the library, directory-creation contention retries into the
empty/lock-only preparation, an active initializer is waited for without
writing, one caller initializes config and ledger under the init lock, and a
concurrent library caller receives only the fixed already-initialized refusal,
which the front door treats as success.

Pool preparation adopts an idle legacy row only when the kernel confirms its
recorded Oxide holder PID is absent. A live or unverifiable holder keeps the row
unavailable. Adoption creates no pin. A Barge error while resolving or adopting
the row keeps that row out of service permanently and reports the open as
reconciliation-blocked; it no longer refuses every later command.

### Disk syncs and locks

A lease, return, recovery or eviction syncs its files with the pool and
admission locks free (oxide#538). It gives the pool lock up while the staged
ledger reaches disk, then checks that the ledger and the pending-eviction list
are still the ones it read. If not, nothing was published and the whole
operation runs again from the current ledger. Each conflict means another
command finished a write. After four attempts the usual pool-lock deadline
applies. The renamed files' directories are synced after the last unlock, before
the operation reports success.

A few writes still sync under a lock, because what they decide must not change
before it is durable and no ordinary warm command makes them:

- the first write of a pool and of each new writer generation;
- removable registration, mode changes and drive selection when the drive's
  recorded state changes;
- owned-output initialization, adoption and detachment, once per checkout;
- `oxide clean --slots`, which holds admission for its whole run;
- held-slot eviction and quarantine of an unreadable pending list.

A long hold in one of these is recorded with its slowest
[operation and file](workflow.md#status-and-inspection).

## Front-door control directory

`oxide-managed` holds the front door's state: record locks, clean barriers,
and affinity. These describe Rust command workflow, not generic storage
ownership. Output receipts describe selected member links. Barge pins protect
the selected roots independently of command lifetime. Newer control formats
keep the existing forward refusal and installed-binary handoff. Existing pools
can retain legacy `oxide-managed/seeds/` sidecars. Oxide ignores them.

## Commands

- **Admission** takes an exclusive Barge hold before returning a slot.
- **Release** may run bounded stale-unit pruning on a warm Cargo layout-v2 slot
  while the caller still holds that exclusive Barge hold and after positive
  writer closure, before taking the pool lock to run the closing measurement
  walk and mark the slot idle.
- **Return** (release, unshare and discard) removes the owned child temporary
  directory and flushes a removable volume while the slot is still held and its
  record lock fences it. Both run before admission is taken, and neither holds the
  pool lock during the flush. The ledger then returns the lease, and admission
  publishes the flush outcome with the idle record. A failed or unconfirmed flush retires the record and keeps the
  lease held. A crash after the flush and before the release leaves the slot held,
  and the next recovery flushes again before the slot can go idle.
  After a child exits and Oxide confirms its writer group has closed, a timeout
  taking the pool lock preserves the child's result if the running record
  still identifies the exact lease and group. Oxide warns once and reports the
  lease as held. Normal admission recovers it under the same custody and flush
  checks as an abandoned lease.
- **Release measurement** records a bounded measurement of the closing slot and updates the
  Rust lease state before the caller drops its hold. That one walk is bounded well
  below the pool-lock wait, so no other command waits behind it.
- **Recovery** on directory pools can mark an abandoned owned slot idle once
  its Barge hold is available. On removable pools, pool opens leave abandoned
  slots held. Oxide checks writer closure under the command record lock, takes
  the Barge root hold for an owned slot, and journals held-lease recovery.
  It flushes outside admission and the pool lock before settling the exact
  lease. An active record whose slot is already idle also needs a fresh flush
  before Oxide makes its affinity available. A claim that never acquired a
  slot can reset immediately. A failed or unconfirmed flush retires the
  record. When the registered volume is gone, Oxide records the
  loss and, after proving writer closure, evicts a lost held slot directly.
  The hold and process-group checks cover cooperative writers.
- **Children** inherit the actual root hold on Oxide's launch route. A child that
  closes inherited descriptors, or an unrelated unheld writer, is outside the
  guarantee.

## Capacity and eviction

Budgets are soft admission figures. New-slot admission uses
[recorded per-slot accounting](#recorded-per-slot-accounting) against the pool
budget. Both new-slot and warm admission read removable free space
against Barge's reserve and floor. Below the reserve they evict idle ledger
candidates by ID and reread free space after each eviction. The warm root being
granted is excluded from that candidate set. Low space never silently selects
another volume.

For pool-wide eviction, Oxide ranks eligible idle slots in this order, least
recently used within each tier:

1. A positively absent checkout whose pool control record matches the slot's
   affinity and workspace, when every non-retired record with that repository
   identity has a recorded checkout and every one returns not-found. This uses
   the same repository identity as cross-checkout reuse.
2. Other positively absent checkouts, including those without conclusive
   project evidence or without a matching control record.
3. The remaining checkouts, including those with a missing or inconclusive
   workspace observation.

Checkout probes are bounded metadata lookups made before the pool and
admission locks. The observations only affect ordering. The front door's
[per-project cap](workflow.md#slots-and-admission) has its own order.

Eviction takes an exclusive non-blocking hold, rechecks the durable pin under the
area lock, and renames into Barge trash. Deletion needs the matching marker,
follows no symlink and crosses no mount. Oxide has no per-entry deletion journal
and no descriptor census.

### Deferred eviction (oxide#324)

Barge's public eviction is one call: it checks the marker, the hold and the pin,
renames into `.trash/` and deletes the tree there. Deleting a large slot tree took
seconds while the pool lock was held, so every other admission waited behind it.
The decision is committed under the lock instead: a bytes-free inventory skips a
held or pinned candidate, one bounded `oxide-managed/idle-evictions.json` record
names the pool, slot generation, Barge root, area folder, root path and the
recorded size (marked approximate when no observation was current), and once that record
is durable the ledger row is dropped and saved. A settle pass that runs in
between leaves a root the ledger still names alone. The record is the commit point: the root is out of the
ledger, so no admission can grant or reuse it. If another command finishes the same
eviction first, both report success.

Barge's eviction then runs with the pool and front-door admission locks released,
from the command that decided it or from a later one. It reports a trash copy that
stayed, and the record is kept until Barge's rename commits, so a later pass asks
again. Free-space pressure is the exception: it must observe the bytes a deletion
returns before deciding again, so a reserve eviction stays one inline call. A full
record list also falls back to the inline call rather than grow the file.

A mutating open drops a record whose recorded root path is absent, because Barge's
rename already committed and its trash is swept by the unlocked settlement pass,
even when no pending records remain. It also rolls a committed decision forward
when its `(slot, incarnation, root)` row is still recorded — the state a crash
between the record and its ledger save leaves behind: the row is dropped and
saved, and the record is removed instead when that save fails, so no record ever
names a live row. A ledger save that fails while the decision is being made is
rolled back in place: the row stays recorded and the durable record is removed,
so the settle pass that runs beside the command never evicts a root an admission
can still grant. An unreadable `idle-evictions.json` is quarantined beside itself
and the open continues: no deletion is invented from it, its roots stay as
recorded, and the library's ledger view reports the open as
reconciliation-blocked.

A sweep failure is reported and does not prevent settlement of other recorded
roots. A record whose root is still present stays for a later pass; recovery
never deletes it directly.

A command hands off pending evictions and any remaining Barge `.trash/` entries
(in flat `slots/.trash` or legacy nested `slots/<folder>/.trash` areas) to a
detached `__oxide-settle-trash` worker (oxide#438), serialized per pool by a
non-blocking exclusive lock on `oxide-managed/trash-settle.lock`. The worker
runs with null stdio, its own session, and all inheritable descriptors above
stderr closed, with the pool, admission, slot, and host-permit locks released.
Deleting an evicted slot's trash never extends the command's exit wall time.
Any kept-trash, pin/hold, or sweep-failure diagnostics from the worker are
persisted in a bounded `oxide-managed/trash-settle-diagnostics.json` file and
atomically drained to stderr by the next command (or at closeout when the
worker already finished).

At closeout, a command returns its slot and any borrowed host permit (oxide#390),
reaps a worker that already finished without waiting, and detaches any worker
still running. On a signal or latched budget stop it exits immediately without
spawning a new worker. If the detached worker crashes mid-deletion or a command
exits before hand-off, the kernel releases `trash-settle.lock`, the durable
record and Barge `.trash/` stay on disk, and the next command resumes them. A
slot kept held for unconfirmed writer closure stays held.

A held eviction checks the writer generation and exact lease under the pool lock.
It first writes a private, versioned intent bound to the pool, lease, Barge root
and parent identity. A normal refusal clears the intent and leaves the control
files and ledger unchanged; a root another writer still holds or a pin still
protects is reported busy, and a clear that fails is a pre-commit error rather
than a settlement. When the fence must advance, the fence is published
after the rename and before the revised ledger is saved. The intent is cleared
only once that ledger is durable. A settlement failure, including a failed sync,
keeps the intent for recovery. If Barge moves the root but cannot delete the trash
entry, Oxide settles the intent and reports the deletion failure as post-commit.

On the next locked open or exact retry, Oxide clears an intent whose original root
is still present. It retires the matching ledger row only when the original parent
is verified and both the recorded root ID and its path are absent. It leaves
unrelated missing roots, substituted paths and uncertain custody alone, and never
repeats the Barge eviction. An intent this open cannot prove — a substituted
parent, another volume, an unreadable root — is quarantined rather than allowed to
refuse every lease, release and prepare: its row keeps exactly the recorded
generation and stays unavailable, the intent stays for a later pass, and the open
reports reconciliation-blocked.

### Admission observations (oxide#317)

Oxide keeps the last 32 observed holds for each lock in private diagnostic
sidecars. The pool history tracks accounting sub-phases, operation counts and
fallbacks. With `OXIDE_VERBOSE=1`, the build summary names the phase for pool holds over two seconds,
holds with more than one byte walk, and holds with an unavailable Barge inventory
count. The front-door history covers slot acquisition and return. It partitions
hold time into control and queue work, preparation, sizing, root creation, Barge
holds, the pool lock wait and section, ledger I/O, flushes, recovery and hold
cleanup. It counts byte walks, entry probes, inventory operations, control
records scanned or encoded, control lock probes, and permit notification checks. History publication follows lock
release and uses atomic replacement without a disk flush.

Inventory-scaling admission work runs outside the pool lock (oxide#405):
directory-pool abandoned-hold probing and acquisition, idle-root existence
scans, warm-reuse and fresh-root Barge hold acquisition, ceiling victim selection, and ceiling
refusal diagnosis are prepared before taking the pool lock. Under the pool lock,
Oxide re-validates only the affected slot identities, ledger rows, and O(1)
single-slot hold/pin/marker checks; any concurrent change (including a config
change) drops the pool lock before releasing unused holds or discarding unused
roots and retries up to a fixed bound before falling back. Abandoned-hold
reconciliation and idle sizing fence the Barge lock inode for a
verified root. Closing these temporary fences skips Barge's advisory activity
update and its recursive walk. Slot writers still hold a Barge grant. Fresh-slot admission
also measures idle roots without a recorded size outside the pool lock, under
their Barge holds or after establishing that a plain legacy directory's
Oxide holder is absent. This includes roots being recovered from a crash. Oxide
keeps the exclusive Barge hold through the locked recheck of the idle row,
lease generation and root identity and through the ledger write. A changed
candidate is retried. Admission prepares its next attempt after releasing
both locks, so measurement holds cannot change victim selection. Out-of-lock
sizing reads directories in fixed 4 KiB kernel chunks with O(1) `lseek` on
child-directory returns (never buffering or sorting directory entries and with
no artificial 200,000-entry or depth ceiling) under one continuous exclusive
Barge hold through the locked commit. Zero byte counts are ever carried across
separate Barge holds, so a cooperative writer cannot mutate an already-visited
file or completed subtree between passes and corrupt accounting. If a pass hits
its per-slot time budget, Oxide records only a small timeout counter and
round-robin sequence in `oxide-managed/sizing/<slot_id>.json` (bound to store,
slot, incarnation, lease generation and root identity). Each fresh admission
attempts at most one previously timed-out slot (least-recently-attempted first)
under one aggregate sizing deadline (capped at 2 minutes across the entire
admission, or 60 s when no escalated slot is present) until one fenced walk
completes. Partial byte counts observed within the current fenced pass stay
held under their exclusive Barge hold and are revalidated under the pool lock
(retrying on concurrent generation changes). Those bytes feed the
[recorded per-slot accounting](#recorded-per-slot-accounting) for that admission.

A front-door acquisition prepares the slot and its Barge work outside admission.
The pool lock then protects the comparison with the selected ledger view and
the grant's accounting and ledger commit. It is given up only for the
[disk syncs](#disk-syncs-and-locks); a second slot chooser that sees the claim
then finds its record lock held, and a ledger that moved restarts the grant. With the pool
lock held, the front door can try admission once, without waiting. Contention
releases the pool lock and retries. Once admission verifies the control
snapshot and publishes its claim, it drops the gate before the ledger commit
and before releasing any speculative Barge holds or roots. If a final
protection check asks for a retry, the front door settles the claim and keeps
the ticket. Verified size observations can be persisted under the pool lock
before the claim, then a fresh attempt selects from that ledger.

Slot admission samples control records and permit markers before taking
either lock. It also stages any trusted origin update before the gate and
checks the previous origin's file identity before replacing it. The permit
census refreshes after Barge preparation. It subscribes to kernel notifications
on the inherited and yielded markers it relies on, then checks those locks
again. The admission decision verifies the sampled control files and checks
one notification queue. A marker notification or an unreadable queue prevents
the grant. A crashed holder's marker closes through the kernel, so a retry
counts its unsettled record conservatively. A new host permit publishes a
control change. Recovery
holds the abandoned command's record lock and publishes a write-ahead event
under admission, then performs the volume flush outside admission, as
[returns](#commands) do. It then publishes the settled record and recovery log.
A clean settles dead commands through this same recovery, flush included, before
it takes admission to publish its mark. On a removable pool it starts recovery
only when its own checkout has an active record, and then checks every active
record in the pool.
[Slots and admission](workflow.md#slots-and-admission) covers ticket and
host-permit eligibility.

Count one byte walk per root submitted to a sizing traversal, including incomplete
or later-failed walks. Barge's eviction counts reclaimed bytes during deletion,
with no separate sizing walk before rename, so a refusal before the rename (a
hold, a pin, an unreadable marker, a trash that cannot be created) sizes nothing.
A trash sweep likewise reports bytes during deletion.
Above the reserve, the reserve check enumerates no roots. A committed rename whose
trash copy stayed is progress, not a refusal: the caller re-reads free space and
reports the kept tree. Held rows are never walked under the pool lock — their tree
is still being written. Admission charges each reused held slot its own last
complete observation. A held slot without history gets a cold-slot estimate.
An idle slot without a complete current observation gets a separate reserve
on top of its validated partial bytes. The formulas and eviction threshold are
defined in [recorded per-slot accounting](#recorded-per-slot-accounting).

At the slot ceiling, an out-of-lock LRU scan selects the oldest unprotected
candidate (or diagnoses a full-ceiling refusal without holding the pool lock),
and under the pool lock an O(1) marker/pin/hold re-check confirms the victim
before committing its deferred eviction record; a refusal reports held and pinned
counts, other unavailable rows, pending legacy adoption and pin reasons. Default
status reads bounded pin records at the ledger's known paths without enumerating
directories.

## Warm reuse

A compatible idle slot keeps its generation and is not scanned before each grant.
Barge validates and holds the root. Cargo's and Oxide's freshness checks decide
reuse correctness, and a cache hit is never test success. The admission rule is
owned by [warm-reuse admission](warm-reuse-admission.md).

Under Cargo layout v2, long-lived warm slots prune stale and superseded unit
directories (`<profile>/build/<pkg>/<16-hex>/`) once per clean release while
holding the exclusive Barge hold (before the pool lock is taken for release).
Pruning never runs without the exclusive hold, never alters `mtime`, never
follows symlinks or crosses mount boundaries, skips `noatime` filesystems, leaves
layout v1 slots and unrecognized entries untouched, and caps each pass at 500 ms,
16,384 units, 50,000 entries, depth 32 and 256 deletions per release.
In a slot too large for one pass, units already known to be superseded get at
least half of the time and entries.
The slot generation's activity record in `oxide-managed/units/<slot_id>.json`
tracks recent use and where bounded walks resume. See
[workflow](workflow.md#stale-unit-pruning-layout-v2).

## Ledger-only views and passive reads

Membership and workflow rank views read the bounded ledger without walking
payloads. They grant no deletion authority.

Status is read-only. Explicit measurement starts its caller deadline before the
passive open and uses it through setup, accounting and the stability reread. A
partial or unreadable measurement reports unknown capacity. Logical and allocated
bytes stay distinct, and a sample is not a physical peak.

## Slot headroom and ranked replacement

Oxide keeps Rust slot and project headroom, and ranks idle ledger rows by least
recent use. It sends one chosen root ID to Barge at a time. A hold or pin refusal
moves on to the next candidate. If no eligible root can make room, admission
reports a capacity refusal.

### Recorded per-slot accounting

A size belongs to the lease that observed it. A warm grant retains the root's
last complete observation under its original lease ID. Admission charges a
reused held slot that many bytes. Passive status still shows its current size as
unknown. This uses the existing ledger format, and older binaries ignore an
observation from a previous lease.

Release samples only the closing root while the command still holds it, before
taking the pool or admission lock. The locked return checks the store, lease
generation and root identity before publishing the observation. The same walk
supplies the [size Barge records](barge-adoption.md#holds-pins-and-prune). A stale,
incomplete or unfenced sample leaves the current size unknown, as does automatic
crash recovery. Earlier complete measurements remain available as history for
held reuse. New-slot admission samples idle rows without a current record under
one continuous exclusive Barge hold per walk, with the timeout escalation
described above. A complete observation removes its escalation state and is
refreshed at release. Explicit status measurement makes a fresh bounded walk.

The byte budget can retire a measured idle slot when the sum of current complete
measurements, held slots' last complete measurements and validated current-pass
partial bytes reaches the budget. Each retirement reports the slot ID and the
recorded, estimated and budget bytes used in the decision. Count and free-space
evictions have their own checks.

After any byte-budget evictions, admission checks headroom including estimates.
A held slot without measurement history reserves `budget / MAX_SLOTS`, clamped
between 1 byte and 1 GiB. An idle slot with no complete current measurement
reserves `max(max_measured, budget / 12, 1)` in addition to any validated partial
bytes. Estimates can refuse admission and leave idle slots in the pool. When
headroom runs out with unmeasured slots present, admission returns
`CapacityCharged` with the charged bytes, limit, unmeasured slots and remedy.
The host-reserve watchdog and filesystem provide physical free-space safety.

## Limits

This is a cooperative same-user storage library with no daemon and no process
scan. Installation, real-data migration and live-drive qualification are separate
owner actions.
