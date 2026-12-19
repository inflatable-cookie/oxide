# Barge adoption: Oxide's storage authority

This contract owns the split between Barge and Oxide for storage: which library
owns volumes, areas, roots, holds, pins and pruning, and which Oxide keeps for
Cargo, leases and output links. Barge is the storage authority for pool slots,
removable-volume selection, output pins and pruning. Oxide's own owned-delete,
descriptor-census and output-prune engines are removed. The selection and
reservation index remains Rust workflow state for receipts and links. Oxide
sets the [output retention policy](workflow.md#final-outputs) and asks Barge
to evict eligible roots by ID. The [architecture](../architecture.md#storage-invariants)
storage invariants still apply.

## The pinned library

`barge` and `barge-machine` are Git dependencies pinned to one full 40-hex
revision in `Cargo.toml` and `Cargo.lock`. Only test builds request Barge's
`testing` feature.

The pinned Barge reads shared operator files with unknown fields without
rejecting them, and preserves those fields on writes. Applied move and bind
plans remain strict.

It accepts both the previous and short RAM volume layouts. When reading
`volumes.json`, it warns and skips an unparseable entry while retaining valid
volume entries.

[Platform runs](workflow.md#platform-runs) use Barge's own account
(`BARGE_STATE_DIR`, else Barge's default) for targets, machines and leases,
separate from the private pool accounts below.

Barge reads no Oxide format and knows nothing about Oxide. Oxide writes no Barge
marker and no Barge document except through the library.

## Responsibility map

| Mechanic | Owner |
| --- | --- |
| Volume registration, UUID and mount identity, absence versus a different volume | Barge |
| Declared areas, their folder, absent-volume policy and soft cap | Barge |
| Owned roots, their marker and explicit inventory | Barge |
| Cooperative holds (exclusive and shared, inheritable) | Barge |
| Durable pins | Barge |
| Registered volume free space, reserve and floor | Barge |
| Eligibility and execution of each eviction | Barge |
| Marker-checked trash; no symlink following; no mount crossing | Barge |
| Recorded admission bytes and idle candidate rank | Oxide |
| Cargo front door and command and exit routing | Oxide |
| Slots, lease workflow state, compatibility and freshness | Oxide |
| Recipes, profiles, output member links, `exec` | Oxide |
| Platform attachment facts (mounted APFS root, writable), through Barge's `Os` seam | Oxide |

## Platform facts Oxide supplies

- On macOS, a `/Volumes/<name>` path that is an ordinary directory left by an
  unclean detach is **absent**, not a different volume. Oxide answers for drive
  paths and reports the containing APFS volume's UUID for other paths, so an
  internal or budget pool keeps its recorded identity. A drive that returns under
  a different identity is a mismatch: it is refused, never used and never
  silently re-registered.
- On Linux, budget-directory storage reads the kernel filesystem ID through an
  opened directory descriptor and encodes it as a namespaced UUID. A missing
  directory is absent; unreadable or zero IDs refuse. Cross-compilation is not
  Linux runtime evidence.

## Declarations

Each Oxide pool has one private Barge account under `<pool>/oxide-managed/barge/`.
Its area `oxide/pool` keeps the registered slot parent (`<payload_dir>/slots` on a
drive, where `payload_dir` defaults to `oxide-pool` and may be nested, for example
`builds/oxide/pool/slots`; `payload/slots` in a pool directory), so adoption moves
no path. The soft
cap is the pool budget. A removable pool uses the drive's registered reserve and
the product floor; a budget pool has no reserve trigger, and its soft cap is the
admission bound.

Each output location has its own account under
`<control>/output-storage/<parent-path-sha256>/barge` with a literal
`oxide/outputs` declaration. Selections are pinned before link publication and
unpinned after the receipt's durable rename, or when Oxide positively
establishes that the output expired. A root's Barge identity is
recorded with its selection. Its device number is recorded too, but it names
only one mount session; after a remount a removable-volume root is matched by
volume UUID and inode (see [workflow](workflow.md#final-outputs)
for the pruning rule). Expiry preserves that identity by path before
unpinning, and compaction retains identity evidence outside the bounded
registry. Adoption allocates a fresh path when the old Barge identity is
missing, including when a stray carries a copy of the Oxide marker.

Registration imports Oxide's policy into Barge when the volume is positively
present. A nonzero reserve below the default floor lowers the floor to that
reserve, so the floor never exceeds the prune target.

## Holds, pins and prune

- A slot is held with an exclusive `flock` while a command uses it. Output
  roots use shared holds. The hold descriptor is made inheritable before the real child
  launch, so the root stays held until the child that kept the descriptor exits.
- A normal closeout, or a share the freshness gate refused, releases the slot's
  hold with the size its own release walk measured, so Barge does not walk the
  slot again. That walk also totals allocated blocks by the rules of
  `barge::root::tree_bytes`, because Barge's recorded size is not Oxide's logical
  size. It passes the total only when it saw the whole tree after the last write.
- Every other slot hold is dropped plainly, and Barge measures the root itself: an
  incomplete walk, a deferred or failed release, crash and explicit recovery, a
  discarded slot, and a hold taken for an admission that did not use it.
- Holds are cooperative. A child that closes the descriptor, or a process that
  writes into a root without holding it, is outside the guarantee.
- A selected output root carries a durable pin independent of any running hold.
  Oxide releases an expired root's pin through Barge after rechecking its
  checkout and ownership. Barge eviction takes the root's exclusive lock without
  waiting, rechecks the pin under the area lock, then renames into `.trash/`.
  If Barge refuses before the move, Oxide restores the pin it removed.
- The rename into trash is the commit point. A post-rename deletion failure
  retires workflow membership and surfaces the trash failure. A workflow failure
  after the rename reports that the root moved. Neither gives freed-space credit.
  Output prune settles such a root in its registry, reports it as moved to trash
  with deletion failed, and counts it as not freed.
- Deletion never follows a symlink, never descends into another filesystem, and
  removes a trash entry only when its marker still names the area. A crash after
  rename leaves owned trash, which the next prune or sweep removes. A later root
  never reuses an evicted path.

## Transition from existing roots

Oxide's pre-existing roots are not Barge roots. Barge records a folder without a
matching marker as a straggler and never reuses, evicts or deletes it.

- `Area::adopt_root` validates a caller-owned directory inside a declared area,
  writes a `barge.root/2` marker, and refuses a symlink, an unsafe directory, or
  a conflicting marker or ID. Preparation handles at most eight eligible rows per
  command, resolves interrupted adoption by deterministic ID and recorded path,
  and records each row before the next. Lease admission, release and status never
  call adoption.
- Preparation adopts an idle legacy row in place only when the kernel reports its
  recorded holder PID absent. Opaque or malformed holder tokens, and still-held
  rows, stay unavailable. Adoption creates no pin. A refused row stays unowned,
  and unrecorded strays are retained.
- An existing output pin can be released by expiry after the same ownership
  and custody checks as a new pin.

## Capacity and eviction

- New-slot admission reads the Oxide ledger's logical-byte observations and walks
  only rows that lack a current observation. Count, byte and reserve pressure can
  choose a ranked idle slot, and Barge evicts that root alone. Barge rechecks the
  hold, the pin and the marker before trash handling.
- Removable admission checks free space through Barge. It starts reserve eviction
  only below the reserve and rereads free space after each completed eviction.
- An eviction left in trash surfaces an error and earns no freed space.
- Oxide's slot ceiling and byte budget commit the eviction decision under the pool
  lock and let Barge evict afterwards, with the pool and admission locks released
  (oxide#324). Barge still rechecks the hold, the pin and the marker, and the same
  run-then-sweep rules apply. Reserve pressure keeps its inline eviction because it
  needs the bytes a completed deletion returns; see the
  [local lease contract](local-lease.md#deferred-eviction-oxide324).
- Warm reuse above the reserve walks no other payload.
- Oxide's byte walks are counted separately from Barge's internal marker
  enumeration, which is reported as a listing with an unavailable count. Output
  payloads are never measured under the admission lock. The
  [admission observations](local-lease.md#admission-observations-oxide317)
  section owns the measurement rules.

Selecting a volume, refusing a mismatch, falling back while the drive is away
and reporting the fallback in status are ordinary behaviour.

## Removed apparatus

The reset deleted the library and binary observation tapes, the capture wire and
verdict policy, the prune capture harness, the shared-file comparison harness,
its selectors and fixtures, and the qualification and supplier contracts that
served them. The tape modules are gone from source, along with their call sites
and test doubles. Production reads, refusals and writes are unchanged.

## Validation

Ordinary bounded unit and integration tests run on private temporary directories
with a fake volume identity. Validation follows the lean policy in [vision](../vision.md#validation-policy): ordinary tests on private fixtures and an independent exact-head review. There is no native or isolated diagnostic ladder, and no real drive, image, VM, install or live data migration.

- `effigy rust:barge-adoption` runs the workspace suite through
  `oxide nextest run --workspace --all-targets --locked --test-threads 8 --no-fail-fast`,
  with fresh fixture directories strictly below the task TMPDIR. It runs under
  ordinary Effigy admission and has no named skips. The run's directory is removed
  only after a successful run.
- `effigy rust:barge-adoption-linux` compiles all targets for the installed Linux
  target, including the Linux pool-opening regression. It claims no runtime result.

Required coverage: a compatible idle root is reused with its path and bytes, and
a competing exclusive hold refuses the second claim; a pinned root survives prune, an
idle unpinned root is evicted by reserve, and the soft cap evicts only its own
area's roots; an absent volume uses the declared fallback and reports it, and a
different volume at the mount is refused; a fallback root remains resolvable,
holdable and pinnable after the volume returns; deletion does not follow a
symlink or cross a mount, and a trash entry with a foreign marker is kept; the
real child-launch path keeps the root's hold across `fork` and `exec`.

Prune previews name the area, stable root ID, path and expiry proof, and
match any recorded ID. Execution resolves and evicts only that ID; matching paths do not
substitute for identity. Preview uses the passive store and never imports roots,
reconciles the ledger, sweeps trash or declares an area. Its account opens with
`Barge::open_read_only_with`, which never creates directories or lock files.
