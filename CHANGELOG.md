# Changelog

## [Unreleased]

## [0.9.12] - 2026-12-23

### Changed
- `oxide status` labels the config budget as the internal pool's, names the limit that applies to the selected pool and shows the Kache store's size limit. Stale-unit records now go with their slot, and leftovers are swept in bounded batches.
- Prefer evicting deleted checkouts whose projects have no surviving checkout on record, preserving reusable slots longer when the pool is full.
- One-way output receipt change (oxide#548): new profile-layout output receipts, and older ones that a link commit upgrades, are written as `oxide.outputs.transition/4`. Once this version writes a checkout's receipt, v0.9.11 and earlier refuse that checkout as an unsupported receipt version, so keep a v0.9.12 or newer binary for it. Whole-target and not-yet-upgraded receipts stay readable by v0.9.11.

### Fixed
- Changelog fragments that start with a bullet are now rejected, so folding no longer writes a doubled `- - ` bullet.
- Trim superseded Cargo executables and other build units from warm slots while keeping units used by the current build. Bounded scans resume on later releases.
- Reclaim idle Kache 2.5.0 incremental graphs in warm slots while preserving graphs in use by compilers or cross-worktree seed readers.
- Reuse another worktree's warm slot when it also holds registry or Git packages the command's features leave inactive, and keep a refused slot's recorded workspace so deleted worktrees stay first in line for eviction.
- Give recreated checkouts fresh owned output roots so a failed build cannot expose the previous checkout's executables.
- Warn when the freshness gate is off and a checkout's build relies on Cargo's timestamps, including when unignored `target` files exceed the Git snapshot limits.
- Keep waiting for Cargo's package-cache lock while other Cargo commands take turns with it, up to 10 minutes, and take a turn in the same queue. A command still fails after 120 seconds behind one holder, now marked in the message, and gives its slot back if that holder arrives during the freshness check.
- Retry a quick non-zero `kache daemon start` exit once within the existing 15-second total limit, stop any helper left in the failed attempt's process group, report the retry in `OXIDE_VERBOSE=1` output without warning, and include a bounded, escaped line from stderr (falling back to stdout) when the start still fails.
- Give each Barge run on Linux its own Kache daemon over the shared store, so runs that overlap all keep the compiler cache.
- Keep commands running when macOS briefly refuses access to the same mounted build volume, and give time-stamped diagnostics and privacy guidance.
- Reuse a successful Cargo metadata probe when retrying shared slots within one command and its inputs are unchanged.
- Give the Kache seed regression test a fresh bounded sweep for post-build trimming.
- Stop the pre-lease package-cache lock budget test failing on slow machines: create the pool outside the budgeted command and prove the wait began before the deadline ends it.

## [0.9.11] - 2026-12-19

### Added
- Record feedback-time targets for the Nucleus engine and Praxis Rust workspace in the vision document (oxide#533).

### Changed
- Reduce Oxide's own warm-command overhead across workspace resolution, freshness snapshots, uncontended slot admission, check-only stale-unit pruning, release sizing/flush overlap, and lock-watch shutdown (oxide#534).
- Release a slot with the size Oxide already measured, so Barge no longer walks the slot a second time when a command finishes. This updates the pinned Barge revision (oxide#537).

### Fixed
- Start the shared Kache daemon with a private, runtime-owned temporary directory (`<runtime>/tmp`) under a versioned runtime key (`runtime-v2`) and `shim-v4` pre-invocation guard (covering missing and stale sockets) so deleting a command's `TMPDIR` no longer breaks library restores for other builds, while compilers, build scripts and tests keep their chosen temporary directory (oxide#531).
- Start the shared Kache daemon with the runtime directory as its working directory (under a versioned runtime key, `runtime-v3`, and `shim-v5`) so it no longer inherits the first command's checkout — which may be deleted while the daemon lives on, or pin a removable volume — while compilers keep their invoked working directory (oxide#532).
- Start the shared Kache daemon from an empty environment with the same explicit allowlist on Oxide's two daemon start paths (under `runtime-v4` and `shim-v6`), so those paths stop passing caller task/agent markers and project secrets to the daemon while compiler invocations keep their full environment and cache keys and restores stay unchanged; Kache's own auto-start gap can still inherit a compiler invocation's environment (oxide#536).
- A slow disk sync no longer makes other commands wait: control and ledger files are synced with the admission and pool locks free, and a recorded long hold now names the slowest operation and the kind of file it was for (oxide#538).
- Tolerate two commands opening or creating the same new directory-budget or scratch pool at once: a per-pool-path lock in account state serializes first creation across the leaf/binding/host-record/pool-init sequence, concurrent openers wait and then open the completed pool, and `mkdir` or leaf collisions no longer surface as `File exists` (oxide#539).
- On macOS, strip the four-variable SDK and search-path signature (`SDKROOT`, `CPATH`, `LIBRARY_PATH`, `MANPATH`) injected by Apple's developer-tool launchers (`/usr/bin/python3`, `/usr/bin/git`) from leased Cargo builds, `oxide exec` tools and the shared Kache daemon's `SDKROOT`, restoring any pre-existing caller search paths while preserving deliberate `SDKROOT` and `DEVELOPER_DIR` settings so launcher-started builds share Kache keys with plain-shell builds without triggering failing `xcodebuild` lookups (oxide#541).

## [0.9.10] - 2026-12-18

### Fixed
- Restore the compiler cache on the next build after macOS's `/tmp` cleaner removes the Kache runtime directory's ownership marker, instead of leaving it disabled until the directory is replaced (oxide#527).
- Skip full-pool inventory scanning and reconciliation during slot release under admission, avoid holding internal admission while waiting for the removable gate during drive selection and `clean --slots`, and add finer long-hold phases (`removable_declare`, `release_ledger`, `release_control`).

## [0.9.9] - 2026-12-14

### Added
- Each `OXIDE_TIMING` record now names the build that produced it, with the package version and the compiled-in source pin (or `null` when the build carries no stamp), so a benchmark can see a binary swap between commands (oxide#523).

### Changed
- Wait outside admission without leasing a slot when `<CARGO_HOME>/.package-cache` is held exclusively, fail with the holder report at the admission deadline, and include safe recovery guidance in pre-lease wait, in-slot watch, timeout and `oxide status` package-cache lines (oxide#521).
- Integration tests now resolve companion binaries at run time instead of embedding Cargo’s slot-specific binary path at compile time.

### Fixed
- Skip the session-broker fallback test when task scratch leaves too little room for its Unix socket path.
- `oxide clean --slots` now uses the single Cargo workspace the Git root's `AGENTS.md` block covers when no `Cargo.toml` is found, retiring the same checkout's slots as a build run there.
- `oxide outputs plan`, `status`, `adopt`, `detach` and `cancel-reservation` now resolve the Cargo workspace declared in the Git root's `AGENTS.md` when no `Cargo.toml` is found, and accept `--manifest-path`, matching `oxide build` and `oxide clean --slots`.
- The cross-checkout freshness gate now reads the slot's Cargo unit fingerprints and dep-info and refreshes only Cargo's tracked inputs (`CheckDepInfo`, build-script `rerun-if-changed`, and whole-package files only for build scripts without `rerun-if-changed`), leaving non-Rust trees untouched and refusing sharing when slot inputs cannot be established.

## [0.9.8] - 2026-12-13

### Added
- Add `oxide clean --slots` (`--dry-run` to preview), which retires this checkout's idle slots that no other checkout has used, through the existing idle eviction; shared slots, held slots and Barge-held slots are kept with the reason.

### Changed
- Wait for a compatible busy slot before starting a cold local build that would block on the checkout's Cargo artifact lock. Leased tests can still run alongside the build.
- `oxide pool describe --json` checks the drive the way a build's selection does: the mount root, the volume UUID, `Binding::open` and writability. It no longer runs `diskutil` on every call, which took about 450 ms of the command's time. The APFS container and role recheck registration makes is available as `oxide pool describe --json --verify-container`. The JSON schema `oxide.pool.describe/1` is unchanged.

### Fixed
- Wait for a busy checkout build's slot only when its active Cargo graph matches, and give distinct package selections their own warm slots when they publish checkout outputs.
- Fix `oxide clean --slots` to read a registered removable pool as well as the internal one, so the checkout's own removable slots are retired or reported with a reason, and to stop listing slots no record ties to the checkout. A freshly registered removable pool's control directory is now created owner-only, so it opens on the first use.
- Keep slot sizing outside the admission lock so slow disk walks no longer block other Oxide commands.
- Tests now prefer a compatible slot with newer matching build dependencies over a stale slot that ran the exact test selection.

## [0.9.7] - 2026-12-13

### Added
- Leased commands run from the Git root now use the single Cargo workspace listed in the root `AGENTS.md` block when no `Cargo.toml` is found from there (several listed workspaces refuse with the `--manifest-path` to pass).

### Changed
- External-volume pool refusals now explain the explicit scratch-pool opt-in route.

### Fixed
- Prefer the slot that last built the same Cargo graph, report recent graphs in `oxide status` and `oxide status --json`, and name the observed holder of a shared Cargo artifact-directory lock.

## [0.9.6] - 2026-12-12

### Added
- Name the holder of an admission-lock hold of two seconds or more: the process that held it records its pid, command, phase and duration on release, and `oxide status` shows the longest. The canary's hold figure already excludes the wait for the lock; the wait is reported separately.

### Fixed
- Include sibling executables and shared libraries in released `oxide run` snapshots, within bounded preparation limits.
- Wait for Cargo's package-cache lock under the command's admission budget (120 s when unbudgeted) in the freshness check instead of spending the 60 s probe allowance on the wait; observed waits pause the probe allowance, and a wait that still ends names the lock, its holder and the measured wait.

## [0.9.5] - 2026-12-12

### Changed
- Bump the Barge pin to `09c12abd` so a remote run requires a paired daemon that MAC-signs `/v1/state` and its replies, reporting an unsigned or badly signed daemon by machine and reason.
- Bump the exact serde pin to 1.0.230 to avoid yanked serde_derive 1.0.229.
- `oxide test` and `nextest run` now reuse the warm slot of a preceding plain `build`, `check` or `clippy` instead of recompiling dependencies in a cold slot; commands that compile test units against the checkout keep separate slots.

### Fixed
- Fix the session broker fallback tests at deep task scratch roots by placing the trusted fallback base outside the socket fixture.
- Standalone, unbudgeted `oxide run` commands with converted outputs release their build slot before starting the program from a private executable snapshot. If snapshot preparation fails, Oxide warns and runs the original executable under the held lease.

## [0.9.4] - 2026-12-11

### Added
- Print a one-line retry hint after the summary when a leased build fails after Kache's daemon drops a compiler execution response.

### Changed
- Name Cargo's package-cache lock holder and wait in the freshness check and leased builds; a lock-caused freshness timeout no longer tries other slots sharing that Cargo home; `oxide status` shows a held lock with its holder.

### Fixed
- Fall back to a trusted session broker socket directory when the temporary root is untrusted.

## [0.9.3] - 2026-12-11

### Changed
- Bump the Barge pin to 3c5721ee so a user-active placement wait names the presence file's real source, such as `inhibitor`, alongside the compatibility activity source.
- Keep a writable caller TMPDIR on an external or RAM filesystem for leased commands.

### Fixed
- Fix remote build artifact publication for converted checkouts with cross-target member links (`target/<triple>/<profile>`), bind absent unrecorded profile members like local cross builds, and refuse unowned symlinks with clear path-and-remedy diagnostics instead of bare `ENOTDIR`.
- Fixed an explicit nextest profile (`--profile`/`-P` or `NEXTEST_PROFILE`) leasing an unknown-setting slot: building `nextest run`, `list` and `archive` invocations now share the `test` slot class, classified by `--cargo-profile` alone.

## [0.9.2] - 2026-12-09

### Changed
- Shorten, visually separate, and colour Oxide's post-build summary on stderr, with `OXIDE_VERBOSE=1` for internal pool, cache, temp, and flush details.
- Bump the Barge pin to bd8ddd2a so remote placement reclaims ended machine leases.

### Fixed
- Avoid holding internal admission while waiting for the removable pool's admission lock.
- Avoid holding internal admission while waiting for the removable pool during output initialization.
- Make capacity and retained-pipe deadline tests reliable under host contention.
- Return remote placement leases if Oxide unwinds before starting the run.
- Match the live canary's pool check to the shortened verbose detail line, so `effigy oxide:canary` passes on a removable pool again.
- Charge unmeasured idle slots conservatively during fresh-slot admission with detailed `CapacityCharged` refusals instead of wedging the whole pool, and treat tracked files deleted in the working tree as changed content during cross-checkout warm reuse.

## [0.9.1] - 2026-12-09

### Fixed
- Remote placement waits now name each candidate machine and why it doesn't qualify yet, and print a new wait line only when those reasons change.
- Fix glibc builds in Barge containers by giving zig and cargo-zigbuild writable per-slot caches.

## [0.9.0] - 2026-12-09

### Added
- `oxide build --target <triple> --glibc <x.y>` builds Linux binaries with a glibc floor in its own slots and cache entries, cross builds with a missing target or tool refuse before taking a slot, and `oxide targets --json` reports readiness.
- `oxide build --platform` runs on a Barge machine and returns verified, executable build artifacts to the local workspace.

### Changed
- Pin Barge to `6e5c48c3` (barge#279 via PR #294) so timestamp-only root activity writes replace atomically without a flush; ownership markers, size records, pins and areas stay durable.

### Fixed
- Make three more load-sensitive tests deterministic: the platform deadline and signal tests close their windows from an injected clock at a point the fake machine reports, the cargo-cache tests drive Cargo's recorded last pass instead of racing its one-second gate, and the timing papercut test releases the slot holder on the waiter's own host-limit announcement. Align `AGENTS.md` with the `rust:barge-adoption` selector's nextest concurrency.
- Keep the final binaries used by local leased tests in their slot so a concurrent build cannot replace them through the checkout's shared target.
- Test fixtures now refuse unsafe roots and the Barge adoption contract documents the concurrent nextest suite.
- Shrink oversized fixtures in `tests/storage_trash_sweep.rs` and `auto_adopt_tests::fresh_auto_adoption_does_not_measure_neighboring_outputs` (relying on Barge's `a_hold_can_be_taken_while_a_sweep_deletes` test for the mid-deletion concurrency check), and locate the built `oxide` binary relative to the running test executable in `test_temp::tests::oxide_test_and_nextest_restore_temp_after_build`.
- The v2 stray-count test now asserts its exact v2-only file count without depending on scan timing.
- Allow the ordinary test suite to create isolated fixture pools on small volumes.
- Preserve a finished child's exit status when slot release times out on the pool lock, and identify the recorded holder in lock wait messages.
- Unbudgeted commands retry prolonged ticket registration and slot preparation churn instead of failing immediately.
- Prevent compiler cache reuse across glibc floors for leased zigbuild commands.
- Retry nested session broker socket connects with bounded backoff when the outer broker backlog is saturated, drain the non-blocking accept loop until `WouldBlock` on each wake-up, and report broker saturation clearly when retries are exhausted.

## [0.8.0] - 2026-12-07

### Added
- Published release binaries name their source commit and tag in `oxide --version`, without claiming verified provenance.

### Changed
- Update Barge to accept forward-compatible operator files.
- Owned outputs expire when their checkout disappears or after seven idle days by default. Builds repair expired output links, and Oxide reclaims stale roots in the background.
- Move the Barge pin to `7bbecb67` and build `barge-machine` with `default-features = false`, dropping Tokio from Oxide's normal closure.
- Bump Barge to the short RAM volume layout and skip unparseable volume entries with a warning.
- Run the ordinary test suite in isolated parallel processes to shorten validation.
- Document APFS write and cache reuse measurements for incremental agent builds.
- Bump the Barge pin to `7aa7fe4c` so `maintain-config.json` tolerates the optional `budget_s` pass budget.

### Fixed
- Recognise removed checkout ancestor directories when expiring outputs.
- Report partial output prune previews with examined and deferred root counts, and let bounded expiry passes resume from a persisted cursor so each pass reaches different roots instead of re-examining the same prefix.
- Keep removable-volume output roots expirable after the volume remounts: identity is matched by volume UUID and inode, not the mount-session device number.
- Test binaries can retain the caller's temporary directory when build temp moves into a slot.
- Make the load-sensitive suite tests deterministic: assert auto-adoption's walked and measured output counts instead of a wall-clock bound, reduce the warm-pass closeout assertions to what holds for a partial or absent record while asserting the record's write, keys and recorded mtimes in process under unbounded walk limits, and prove the debug walk delay is one-shot from an executed-action count rather than from a second call's duration.
- Warm cross-checkout reuse no longer refuses a tracked symlink to a directory.

### Security
- Update serde_json to 1.0.157 to fix RUSTSEC-2026-0649 and RUSTSEC-2026-0650.

## [0.7.0] - 2026-12-06

### Added
- Add an opt-in breakdown of slot compatibility inputs.

### Changed
- At the project slot cap, prefer reusing another checkout's idle compatible slot (orphaned checkouts first, then LRU live checkouts, retrying remaining compatible candidates on per-slot freshness refusals) instead of evicting and rebuilding cold; hand off evicted-slot Barge trash deletion to a detached, crash-resumable worker so command exit never blocks on trash cleanup.
- Skip automatic output adoption when a fresh checkout already lives on the permanent drive.

### Fixed
- Share one Kache runtime, socket and daemon per store and user instead of starting one per temporary directory, and let an idle daemon exit.
- Fixed `oxide nextest run` and `oxide exec -- cargo nextest run` sharing the quick-profile slot class with `oxide test` instead of taking an unknown-setting slot.
- Fixed removable-volume releases and recoveries holding the admission lock through the volume flush. The flush now runs before admission, under the slot's record lock, and the pool lock is no longer held across it.
- Keep abandoned removable-pool slots out of reuse until Oxide verifies writer closure and flushes the volume.
- Permanent-drive builds no longer warn when a checkout already lives on the drive.

## [0.6.0] - 2026-12-05

### Added
- Run leased commands directly inside Barge slots with their cache and Oxide profiles.
- Prune superseded layout-v2 executable and test units on warm slot release.
- Automatically use an isolated Kache compiler cache when available, with a config opt-out.
- Add Clippy, unused-dependency and dependency policy checks, and pin the Rust toolchain action in CI and release workflows.
- Enable the isolated, 12 GiB Kache compiler cache for Barge in-slot builds when available.

### Changed
- Prefer idle slots from deleted checkouts during eviction while preserving LRU within each tier.
- Unified direct `oxide --platform` remote runs onto remote in-slot `oxide` so remote runs share in-slot profile recipes and compiler-cache setup with Effigy.
- Replace the unmaintained TOML parser with `toml`.
- Share test fixtures and descriptor walks, and simplify lease admission and capacity output.
- Correct Oxide's platform, configuration and CI documentation, and record retained command surfaces.

### Fixed
- Fixed correctness, safety and contention in lease admission and command execution.
- Fixed lease accounting and lock contention, allowed detaching owned output links while their drive is absent, and corrected storage status and volume checks.
- Fix concurrent and nested Kache setup and update Rust workflow guidance.
- Fixed read-only store access, stale staging recovery, wrapper edge cases and outdated project docs.
- Fixed Kache socket paths and suppressed account-pool notices in Barge in-slot runs.

### Removed
- Retire `OXIDE_PLATFORM`; use `--platform` to request remote verification.
- Remove the retired pool migration commands, quarantined-slot release command, launch check, legacy profiles and backend environment flag. Barge machine support is always included.
- Removed unused standalone inventory reporting; bounded accounting remains available to Oxide's Cargo layout and Cargo home commands.
- Remove cold-slot seeding and `OXIDE_COLD_SEED`. Kache provides compiler-result reuse across worktrees when available.

## [0.5.0] - 2026-12-03

### Added
- Allow `oxide exec -- cargo` verification commands to run on a Barge machine with `--platform` or `OXIDE_PLATFORM`.
- Platform runs now support Barge's `+need` suffixes (such as `any+display` and `linux+label=oxide`), hold host display leases through local display runs, surface skipped target notes on `oxide: placement:`, and include forward-compatible `run-targets.json` and `machines.json` handling.
- Remote runs check out clean, initialised submodules at the commits they record, and Oxide pins Barge at d6020d06. Display runs prefer a free remote display target, `+remote` keeps a run off this host, and a host `gpu` declaration satisfies GPU needs.

### Changed
- Tidy the Effigy task catalog with descriptions, groups and internal planner tasks.
- Platform runs use Barge’s grammar and immediately fall back to a matching host when machines are full. Local run-result records now use Barge’s canonical platform names.
- Accept bare architecture names in platform requests as any-OS constraints.
- Remote platform runs now use Barge's shallow-checkout source handling and wake retry.
- Platform runs use Barge's live machine state and wait for a remote slot or an Oxide host permit, showing why the chosen placement won.
- Added a regression check that ordinary blocked polls for the internal pool take admission once.
- Remote shallow checkouts can seed Barge's mirror for later boundary-bundle runs.
- Adopt Barge's remote run image and private-dependency fetch phase.
- Remote runs use Barge's version 2 places: a prepare phase runs `cargo fetch` with network access, then the command runs offline. Prepare failures fall back to a matching host like other pre-start failures.
- Remote runs use Barge's credential relay and operator-mounted tools.
- Allow remote command-phase build scripts to use Cargo's ordinary network behavior.
- Remote runs now fall back locally when source or nested checkout settings cannot travel and the host satisfies the requested platform and needs.
- Remote platform runs now pass the caller's working directory to Barge and label pre-send refusals clearly.

### Fixed
- A command that starts an exec tool no longer fails when a concurrent `oxide status` probe briefly holds the new exec's yield marker. The yield waits a short bounded time for the marker, and still refuses one that stays held.
- A command whose admission budget expires while it hands a slot back or removes its queue entry now exits 124 with its usual message, not 1. Those release waits ignore the admission budget and keep their 120 s bound.
- Pin Barge's remote-run keepalive and idle-timeout handling.
- Cut admission-lock contention under load: blocked queue polls no longer rewrite pool state, and the admission-cost diagnostic is no longer flushed to disk. `OXIDE_TIMING=1` now reports where a leased command's wall time went.
- A command now releases its slot and host build permit before it waits for an evicted slot's trash deletion, so a large deletion no longer holds up other builds. The command still waits before it exits.
- A leased command no longer fails to start when its temporary directory is too deep for the session broker's socket. The broker binds in a short, private per-user directory instead, and nested commands join it as before.
- Report the 256-slot ceiling test's timings as observations while retaining its structural walk assertions.
- Platform runs send the local Rust release to a machine when the checkout pins no toolchain.
- Move inventory-scaling admission accounting out of the pool lock and report `accounting` sub-phases in `oxide status`.
- Keep queued builds off the admission lock until eligible, give slot release priority, and report canary admission work separately from contention.
- Remote platform runs start in the invoking directory, so nested Cargo configuration and toolchain pins apply.
- Measure unrecorded idle slots outside the pool lock so other admissions can proceed during the walk.
- Move slot preparation and crash recovery outside the admission lock, recheck permit-marker changes before granting, and report recent admission-lock costs in `oxide status`.

## [0.4.0] - 2026-11-30

### Added
- Run `check`, `clippy`, `test` and `nextest run` on another platform or machine with Barge using `--platform` or `OXIDE_PLATFORM`, and record results with `--run-result`.
- Add `--no-dep-debug` to `quick` Cargo commands to omit dependency debug information while keeping workspace line tables.

### Changed
- Move Longhorn storage layout to v0.7.0 and take current exact pins for flate2, libc, serde_json and sha2.

### Fixed
- Label leased test and run tools as `build+execute` in the command summary.
- Pin Barge to `4a2c1f92`, retry lock contention inherited from spawned processes, and keep seeding probes single-attempt.
- Update Barge trash cleanup to handle owner-locked folders, and align Oxide's `sha2` pin with Barge.

## [0.3.0] - 2026-11-24

### Added
- Removable pool and outputs directories can be nested under the volume root, for example `builds/oxide/pool` and `builds/oxide/outputs`, via `oxide pool register-removable --payload-dir --outputs-dir`. Registrations are now version 3; version 1 and 2 registrations keep the `oxide-pool` and `oxide-outputs` layout.
- Add `oxide pool relocate` to move a quiet removable pool and its owned outputs to a new volume-relative layout.
- Add `oxide pool upgrade-legacy` to adopt live legacy outputs and clear abandoned slot and output directories before relocation.
- Add the macOS session broker foundation and protocol for nested Oxide sessions and permit borrowing.
- On macOS, nested leased Oxide commands share the outer host build permit, keep their own slots, and inherit the tighter command deadline.
- On macOS, idle `oxide exec` sessions yield their host build permit while keeping their slot. Nested Oxide builds borrow one shared permit on demand, and `oxide status` shows when it is borrowed.
- On Linux, nested Oxide commands join their outer session, inherit its tighter deadline and share or lend its host build permit, matching macOS.
- Added GitHub Actions CI (macOS and Linux) and explicit `workflow_dispatch` binary release workflows for macOS and Linux tarballs with SHA-256 checksums, and updated release and installation documentation.

### Fixed
- Fix the two Linux `-D warnings` dead-code errors with exact `cfg` gates (`PhysicalCoreCount::Available` and `MAX_ANCESTORS`), isolate Cargo stderr test assertions from `CARGO_TERM_COLOR=always` environments, move the CI and release workflows to `actions/checkout@v7`, and harden the timing-sensitive CI tests (launch-check limit margin, atime-prune precondition retries, cargo-cache frequency-gate retries) so the macOS suite passes reliably on loaded CI runners.
- Skip Barge-held idle slots under the second-slot rule, keep blocked waiters from head-of-line blocking unrelated checkouts in the queue, and surface both in `oxide status` and wait notices.
- Fixed `--canary --format-change` failing when a removable pool is registered: the internal-pool copy and its canary crate now live on the internal pool's volume (`--scratch-root`, or the pool's sibling `scratch/` by default) instead of the removable volume's `suggested_scratch_root`, which the staged binary refuses as an explicit internal pool on an external volume.
- Fixed `oxide pool relocate` refusing nested paths under a user-owned readable shared parent: intermediate directories such as `0755 builds/` now pass a not-group-or-world-writable check, while the payload and outputs directories themselves stay owner-only (`0700`). Group- or world-writable parents still refuse.
- Fixed `--canary --format-change` refusing Barge-backed internal pools with `unknown_accounting`: the scratch document copy now carries an empty owner-only `payload/slots/` directory, so the staged binary opens the copied `config.json`, `ledger.json` and `oxide-managed/state.json`, initializes the copy's own Barge state, and upgrades the copied control state, all without writing the live pool.
- Fixed `effigy oxide:canary` failing on the nested removable layout: the live-canary scratch check now accepts a registered payload strictly beneath the mounted volume (such as `<mount>/builds/oxide/pool`) instead of only a flat `<mount>` child, while still refusing a payload equal to, outside, or escaping the mount.
- Update Barge to remove its root marker last during trash purges.
- Stop the 5 s cold-seed work budget from aborting the user's build: when it expires at a complete unit-directory boundary the verified prefix is published and the remaining units build cold, and when it expires inside a unit the attempt is abandoned and the command cold-builds in a newly admitted slot. Safety refusals, the reserve stop, an incomplete recipient walk and the admission budget still refuse as before.
- Bound the Barge slot label length by the pool's slots directory path so `<slots>/<label>-<16 hex>/scratch` fits within the 91-byte Unix-socket bound: a 38-byte nested slots dir like `/Volumes/Stash/builds/oxide/pool/slots` now yields at most a 27-byte label instead of 32. The 91-byte constant lives in the lease library with the child-temporary decision mirroring it, and the fallback label is truncated to fit tiny budgets. Existing longer labels still validate and are never renamed.
- Oxide now exits successfully when a consumer closes its stdout pipe.

## [0.2.0] - 2026-11-21

### Added
- Public repository preparation: MIT licence, Cargo package metadata, a public README and user guides for getting started, commands and configuration, and removal of the private historical evidence directory.

### Fixed
- Harden owned outputs and the storage boundary: bounded process-group Git probes on one shared deadline, umask-free owner-only directory creation, descriptor-relative member ancestors, no-follow root and registry checks, case-insensitive volume UUID comparison, and first-wins inventory tie-breaking.
- - Store recovery no longer reads stale record positions after a removable-volume flush reloads state, custody refuses an unreadable sibling control instead of reading it as clear, and cargo prune writes its temp files exclusively.
- Harden the front door and support seams: every budgeted release path emits its one terminal budget event with the lease state the release really left and the exact exit code (127/126 for a tool that could not start), `oxide exec --help` prints usage with no budget or descriptor side effects, `status` names the internal pool as the fallback when the removable pool is selected, `clean` counts the target only when it is removed, and config, Cargo home, temporary-marker and `effigy.toml` reads open each file once under a bound instead of checking and reading it twice.
- Harden the tests, scripts and docs that guard seeding, scratch status and the installer: the cold-seed opt-out regression is now self-contained instead of an ignored baseline comparison, the installer reads live documents and validates scratch through no-follow descriptors with bounded Git, the `rust:barge-adoption` fixture root is reported when a run is interrupted, and the seeding, output-migration and adoption docs match the code.

## [0.1.0] - 2026-11-20

### Added
- Rust/Cargo 1.100 foundation qualification recipe (oxide#083): migrated focused oracles, a gated two-phase capture producer and the Cargo `3acc79c0c` source facts. The one diagnostic ran and failed on a fixture premise (undeclared `OXIDE_SCRATCH_ROOT`), so 1.100 has no verdict; the fixture declaration is corrected in source but not re-run.
- Recorded the oxide#305 source-and-receipt assessment of the two repeated Barge qualification census stalls under the deployed default supervisor: the post-stop census round never returns (settlement frozen at round-start, join expired, no census message), the receipts cannot decide blocked versus slow (the packets' source manifests bind the runner to the deployed default fcfda2b0), the recorded replacement-worklist and candidate work do not cover that demonstrated path, and the smallest next route is one separately activated observation-only diagnostic; closure semantics and both retained roots stand unchanged.
- Added the oxide#306 observation-only census-stall diagnostic and its fixed Effigy `proof:census-stall-observation:test`, `proof:census-stall-observation:plan` and heavy `rust:census-stall-observation` selectors: the pinned qualification bootstrap's minimal outer actor bounds the whole observer (guard 270 s, worker 286 s, actor KILL 293 s, finish 299 s inside one ≤300 s occurrence), the worker spawns the unchanged deployed default supervisor (`bounded-test.py` `fcfda2b0…`) around a synthetic declared-exit leader on the verified Stash route, checks the receipt's `command` against the inner leader command the pinned runner's own parser constructs, settles its own unreaped guard child on every post-spawn path, records only that run's guard/leader/monitor/census-thread identities with thread CPU/run state and a count-only process-table size and load under fixed caps, and classifies `reproduced_discriminated`, `reproduced_insufficient`, `not_reproduced` or `observation_incomplete` while always recording `qualified: false`; source and effect-free readiness only, with the one actual occurrence separately owner-activated.
- Added the Relax quick-run trial apparatus (oxide#307): the effect-free `research:relax:test`/`research:relax:plan` selectors and the planner-activation-gated heavy `research:relax:diagnostic`/`research:relax:measure` selectors around `scripts/relax-quick-trial.py`, with committed fixture crates under `fixtures/relax-quick-trial/`, comparing the pinned Relax engine (makepad/relax `aa540c1468844af159e2f106d31966b84be9fdf1`) with stable-LLVM quick execution on isolated fixtures under the qualified shared supervisor. Final scoped outcome: a compatibility no-go for the tested pin — the one reached snapshot case recorded 20 unresolved `core::arch::aarch64` intrinsics in `zmij-1.0.23` under the pinned engine (hash-bound retained stderr), the resource occurrence was budget-stopped UNCLOSED at 4100.6/4096 MiB with no receipt, samples or timings, and the recommendation is not to integrate this pinned engine; scoped to this tested pin/platform, preserving the apparatus and histories. No product behaviour, recipe, default or dependency changes.
- Added the focused Relax compatibility recheck apparatus (oxide#308): the effect-free `research:relax:compat:test`/`:plan` selectors and the planner-activation-gated heavy `research:relax:compat:diagnostic`/`:qualify` selectors around the new compat modes of `scripts/relax-quick-trial.py`, with committed fixtures under `fixtures/relax-quick-trial/compat-fmt`, `compat-crc32` and `compat-hello`. It asks only whether the newer pinned Relax engine (makepad/relax `6ea9d063…`, tree `514321c9…`, 2026-11-12, MIT) clears the observed ARM64 intrinsic blocker on actual float formatting and the UNCHANGED prior Oxide workload (`61a55ebb…`): serde_json 1.0.151/zmij 1.0.23 and crc32fast 1.5.3 at the workload lock's exact checksums, plus the snapshot's read-only `--help` route, compared byte for byte against plain Cargo. Freshly built engine and probe targets are retained through an occurrence and cleanup belongs solely to the qualified shared supervisor; no private process census or in-run deletion exists. The three spent uncounted author diagnostics ended in a **scoped compatibility no-go**, recorded with the owning research notes. The completed one at source head `7bb9dcea` (Darwin arm64, Rust 1.97.1, the unchanged `61a55ebb` workload) ran all seven case rows: serde_json/zmij float formatting **matches** the Cargo baseline exactly (3063 bytes, exit 1, SHA-256 `b93a9c3b…`, including that pair's known non-roundtrip `3fefffffffffffff` → `0.9999999999999999` → `3ff0000000000000`), crc32fast **matches** (196 bytes, exit 0, SHA-256 `a7a1aec3…`), and the unsatisfiable source-constrained control **matches**. The unchanged Oxide workload's `--help` route does not: Cargo exits 0 with 4412 bytes, while Relax exits 101 with no stdout and 2161 stderr bytes carrying a front-end panic (`range start is greater than range end in BTreeMap` at `libs/relax/front/src/preload.rs:372` and `lazy.rs:469`) while parsing `libc-0.2.190/src/unix/mod.rs`, with `serde-1.0.229` in the failure chain. The original intrinsic blocker is therefore cleared on these probes while this pin remains unsuitable for the quick path. The same occurrence observed a 2237.0 MiB sampled peak of the fixed 4096 MiB monitored scratch (no fit refusal), 149.1 s of the 600 s limit, 48/48 direct children reaped, and a qualified supervisor closure with a joined deciding and final certain-empty census, no survivors, fault or deadline; the bounded receipt carries 4 of the 7 case rows as an excerpt while the hash-bound samples artifact carries all seven. Both earlier diagnostics remain spent with no compatibility credit: the first contradicted a Cargo-baseline oracle and an archive `.orig` premise, and the second refused legitimately growing lock-listed extraction before any Relax arm, which the extracted-source comparison now per-package admits only after archive authentication. The counted author qualification was never activated because compatibility failed, no timing or performance comparison was measured or is justified, and the 307 no-go for its own pin stays exactly as recorded. No product behaviour, recipe, default, dependency, installation or consumer changes.
- Draft a proposed cooperative qualification acceptance contract, preserving independent safety and evidence gates without activating a replacement execution policy.
- Design the nine remaining qualification input suppliers: their owners, seams, required evidence and refusal dispositions, the actual direct-parent graph, one 600-second origin, the census and image-attachment providers, the accounting inventory and the finite implementation breakdown.
- Add a staged live-pool canary with new-slot and warm-reuse timing and an optional install receipt gate.
- `oxide:canary --format-change` upgrades a read-only copy of the live control and ledger documents with the staged binary and reports PASS or FAIL, so a format-changing release can be canaried without writing the live pool.
- Cargo 1.100.0 (`3acc79c0c`) is a verified release. Its build-dir layout v2 is read from the directories Cargo wrote, so stray detection reports `build/` intermediates instead of `none`, and cross-checkout slots share through the freshness gate. Cold-slot seeding skips layout v2 with a named reason. Cargo 1.97.1 behaviour is unchanged.
- Cold-slot seeding supports Cargo 1.100.0's build-directory layout v2. A cold slot clones complete eligible registry library units, including split-debuginfo objects, from an idle same-volume donor. Cargo decides whether to reuse them.
- Prune stale unused Cargo layout v2 unit directories (`<profile>/build/<pkg>/<16-hex>`) in warm slots under the exclusive Barge hold after clean builds, leaving active units, layout v1 slots, and unknown entries untouched within bounded walk and time limits.

### Changed
- Adopt canonical Northstar changelog fragments and enforce the repository's unreleased entry checks.
- Propose the joint Oxide/Barge protocol for mechanism-only output deletion: Oxide keeps eligibility and durable prune intent; Barge re-proves and deletes the covered v2 root under a new area-scoped grant. Recovery keeps exclusion while a Barge quarantine leaf or pending intent remains; lookups distinguish unknown from absent; generic Barge release cannot construct or settle `oxide_outputs` units; group intents are one physical root; `caller_intent_id` is proposed Barge work, not shipped; covered fence is `oxide.outputs/3` at state version 4; same-call pre-intent `Locked` rollback is only the first adapter call after a freshly published Oxide intent; a resumed `Locked` keeps pending; D3 cutover, keep-rule and adapter R4-gate reduction are operator-ruling items.
- Recorded source-only design authority for Barge's bounded shared descriptor listing, preserving implementation and execution gates.
- Recorded authority to implement and qualify Barge's reviewed bounded descriptor listing on disposable fixtures before reconnecting Oxide.
- Record the adopted cooperative acceptance target for future 309 work.
- Record the selected retained-image qualification policy in the future cooperative contract without activating execution.
- Record the selected bounded Nucleus/Effigy common-clock source tranche, requiring an agreed source-supported interface before authoring and preserving qualification and consumer gates.
- Record the prospective sleep-counting host clock ruling for the bounded common-clock source tranche, preserving original-origin and narrowing requirements, historical evidence and later qualification gates.
- Record the direction to decouple Oxide proofs from Nucleus mechanics, superseding the cross-project qualification target with ordinary Effigy execution and source/evidence review.
- Record the selected bounded source cleanup and ordinary Effigy proof route for oxide#309, followed by retained independent source/evidence review.
- Reconcile the qualification supplier contract with Effigy's reviewed 038: withdraw the provisional duration handoff, record unsupported original-clock coverage and missing wait receipts, and preserve all implementation and qualification gates.
- Oxide now links the lean Barge library for volumes, roots, cooperative holds, output pins, pruning and trash. Preserve warm reuse, output links and explicit adoption; remove the old deletion, census and capture machinery. Bind prune plans to recorded root IDs, honor measurement deadlines from entry and preserve explicit-pool refusal hints. Keep Linux directory pools usable and report registry publication failures after pruning. Use Barge’s read-only opener for previews and its atomic root identity check through eviction.
- Recorded the current lean Barge library direction and ordinary review boundary, superseding the historical capture, custody and qualification programme without changing installed storage.
- Keep a verified previous Oxide binary for rollback, report earlier processes after installation, and refuse stale writers at the pool and admission locks. Recover interrupted held evictions from their recorded lease and root.
- Report admission lock time and byte walks, resume legacy imports in batches, and explain held and pinned slot-ceiling refusals.
- Pin Barge at barge#088: a volume is registered or identified only at a mount root, so a stale `/Volumes/<name>` directory stays absent instead of becoming the internal volume. Supply an internal pool's containing APFS volume identity from Oxide's own seam, and add regressions that a plain directory at a removable path is never treated as the internal volume while a detached drive still takes the warned internal fallback.
- `oxide:canary --scratch-root` now runs a fresh scratch pool with no live pool contact and no live-version check.
- Pin Barge's lock-releasing trash sweep so area holds can proceed during deletion.
- Oxide's own toolchain is Rust and Cargo 1.100.0. `rust-toolchain.toml` pins that channel with its `rustfmt` component, and the root package declares `rust-version = "1.100.0"`; edition stays 2021. The workspace builds clean on 1.100.0 under `-D warnings` with no source changes needed for never-type fallback or new lints. Cold-slot seeding keeps its 1.97.1 adapter, and `clean --cargo-cache` still requires Cargo 1.97.1, so neither claim moves with the pin.
- Split `src/bin/oxide/outputs.rs` into focused submodules under `src/bin/oxide/outputs/` (`adopt`, `bind`, `clean`, `exec`, `git`, `plan`, `receipt`, `root`, `transition` and `tests/`) and deduplicated `clean_placement` root validation (`validate_clean_selected`), `binding_for_selected` and `sha256_hex` without changing `pub(crate)` signatures or product behaviour.
- Split the 8.9k-line `src/bin/oxide/store.rs` into focused submodules under `src/bin/oxide/store/` (oxide#345): `mod.rs` keeps the store, its control state and pool opening, with `admission`, `release`, `recovery`, `seeding`, `barrier`, `status`, `outputs` and `control_io` owning one concern each. The admission attempt and the owned-outputs initialization are now short orchestrations over named helpers. No product behaviour, `pub(crate)` signature or `state.json` wire format changed.
- Split `src/bin/oxide/main.rs` into `status.rs` (`oxide status` reporting) and `runner.rs` (leased invocation stages, `run_owned_program`, `TrashSettler`, and summary reporting), keeping `main.rs` as the CLI dispatch entrypoint with no behaviour changes.
- Split the lease pool into focused submodules and share one atomic private-file write for the ledger, control state and seed sidecars, with no behaviour change.
- Verify Cargo 1.100.0 native `debug` profile behavior vs Cargo 1.97.1, document in `docs/knowledge/contracts/workflow.md` and `docs/knowledge/contracts/stable-cargo-profiles.md` why Oxide keeps its `dev` environment recipe (`CARGO_PROFILE_DEV_DEBUG=full` and `CARGO_PROFILE_DEV_BUILD_OVERRIDE_DEBUG=full`) across Cargo 1.95.0–1.100.0, and add real-Cargo regression tests covering both Cargo 1.100.0 and Cargo 1.97.1.
- Qualify `oxide clean --cargo-cache` on Cargo 1.100.0 (`3acc79c0c`) alongside Cargo 1.97.1 (`c980f4866`), verify Cargo 1.100.0 `gc` trace and closed-proxy containment facts, add end-to-end regression tests, and update workflow and toolchain docs.
- Record approval to implement and qualify the narrow Barge deletion handoff on disposable fixtures, with live adoption still held.
- Recorded the lean validation policy for all Oxide work in AGENTS.md and vision: ordinary tests plus one independent exact-head review, with no native-proof or reviewer-native ladders; older tier and supervisor rules are history.
- Record the direction to simplify recovery across Oxide and Barge through a source-only review of one operation journal and durable caller hooks before extending the current integration.
- Record approval to implement the reviewed single-authority recovery design in bounded fixture stages, removing the old caller coordination after independent review and qualification.

### Fixed
- The installer's `authenticate_pin` fetches the advertised main tip into a private per-invocation ref deleted in the same call and decides only from that ref, so concurrent fetch activity can no longer change the source identity through shared `FETCH_HEAD`.
- Restore walk-free slot budget and removable reserve checks, and let closed legacy slots be evicted.
- Let Oxide upgrade version-9 pools when admission is busy and explain control-state refusals.
- Keep output adoption responsive by using Barge metadata and reusing recorded root IDs under the admission lock. Let a converted checkout rebuild a missing profile member locally in ephemeral mode.
- Waits on the pool lock and admission-class locks end at the admission window or after 120 s, naming what they waited on; eviction messages now say an idle slot was evicted, never that a held slot was deleted.
- Idle eviction is now decided under the pool lock but performed by Barge with the pool and admission locks released: a bounded `idle-evictions.json` record names the root, and a settle pass (the command that decided it or a later one) lets Barge recheck the marker, hold and pin, rename into trash and delete. A ceiling or byte-budget admission no longer spends its lock hold walking and deleting the evicted tree; reserve pressure keeps its inline eviction because it needs the freed bytes. The dead holding sweep and its messages were removed, and a fresh pool skips `tmutil addexclusion` when `tmutil isexcluded` already reports it excluded (about eleven seconds on this host).
- Lease core correctness: a deferred idle eviction whose ledger save failed is rolled forward on the next reconciling open (and its hand-off record removed when that save also fails), a fresh Barge root is evicted when its row cannot be recorded instead of leaking an unrecorded marked root, and one unresolvable held-eviction intent, unreadable `idle-evictions.json` or Barge adoption error now quarantines that object and reports `reconciliation_blocked` instead of refusing every lease, release and prepare. The settlement pass checks the writer-generation fence, a committed rename with kept trash counts as progress for the reserve loop, held rows are charged an estimate instead of walked under the pool lock, the release walk has its own bound well below the pool-lock wait, Barge's held/pinned refusals are classified by one pinned-text helper, `evict_held` reports busy rather than unknown custody, and the `DBG` diagnostics and duplicate `grant_from` are gone.
- Command front-door corrections (oxide#326): `oxide run` keeps a caller's json `--message-format` instead of replacing it and refuses a human one, help forwards the caller's whole Cargo request (an external subcommand's arguments included), `run` reproduces Cargo's run environment (`CARGO`, `CARGO_MANIFEST_PATH`, `CARGO_PKG_*` and the loader's library search path) and survives a closed stdout. Job control forwards SIGQUIT, continues a stopped group after a forwarded signal, gives a background group `/dev/null` stdin and no longer hangs the terminal on Ctrl-Z, a signal after Cargo never launches the program, the exit code and the budget event agree, a non-UTF-8 argument no longer hides `--manifest-path`, and the hand-off refuses a group- or world-writable candidate.
- Fixed the owned-outputs paired fence upgrade to check writer closure, and made every reader of the paired pool's control state refuse on an unreadable or parser-rejected document instead of treating it as clear.
- Config and support fixes: over-cap or unreadable child output now refuses on every path; `clean --cargo-cache` refuses rustc/rustdoc overrides; damaged guidance is uncertain instead of "not adopted"; `clean` and `child_temp` remove through held directories and never follow a swapped-in link; scratch leaves and slot markers are no longer left half-made; the layout honours `CARGO_BUILD_TARGET`; `.gitignore` rewrites keep their permissions; a denied pool ancestor refuses instead of reading as missing.
- Cold-slot seeding now bounds donor work by catalogs rather than idle slots, so a seeded recipient or a slot without a catalog no longer crowds a real donor out of the eight-catalog read. An interrupted sidecar write's temp file no longer counts against the 24 MiB sidecar family and an old one is reaped. A seed whose every clone has verified is no longer refused on a small work-deadline overrun. Library plan checks refuse any unit outside the v1 scope, and catalog validation now requires a unit's target and its 16-hex identifier to agree across the fingerprint directory, artifacts and `.d`. A `[lib]` manifest's `crate-type` is honoured, an rmeta-only unit from a check-built donor is offered whole, and selection reports a reason instead of a bare miss.
- Make the synthetic test suites and the installer clean up after themselves on failure, stop timing-dependent and panicking test cleanup, and let `offline-seed:test` run with no arguments.
- Output prune now settles a root Barge moved to trash before its deletion failed, reports it as not freed and exits nonzero. An unfinished historical prune intent keeps only the root it names. A failed removable-volume registration rolls back its own pool directory, and an unreadable Barge registration refuses instead of falling back. Reserve is documented as a prune trigger, not a selection refusal.
- Owned outputs: `detach` records its opt-out before it removes the link, so an interrupted detach is not silently re-linked; rerun `oxide outputs detach` if the owned link remains, or the next bind creates a real directory if the target is missing; `Detached` and `Pruned` are classified by one rule (a pruned checkout no longer refuses a locally keyed command); member directories are created relative to the root without following a symlinked intermediate; and the prune-intent instructions name the real recovery path instead of the removed `resolve-intent`.
- Owned outputs: a refused `adopt` releases the checkout's clean barrier; the local-root ignore check uses the hardened bounded Git probe and fails closed; a rolled-back layout migration removes its staged `<triple>` directories instead of failing `ENOTEMPTY`; `oxide outputs plan` opens the Barge account read-only; a raced owned directory, a root marker and a marker read or digest refuse a symlink or non-file; and the usage text and dispatch no longer describe the retired `resolve-intent` or the old whole-target link.
- Store and lease-core corrections (oxide#337). A removable volume's reserve is now applied only to the removable pool and read from its paired internal control; a failed slot attempt removes its wait ticket; crash recovery re-locates its record after a reload; pool creation no longer reports success for a failure other than the already-initialized race; and the writer-update refusal is consumed once instead of poisoning later commands on the same thread. A deferred idle eviction whose ledger save fails is rolled back instead of leaving a hand-off record naming a live row, the settlement pass validates its pool read-only before locking it and reports a Barge custody failure as such, and one protection listing now decides every victim of a byte-pressure loop. Emptying `idle-evictions.json` is synced, private directories are created owner-only in one step, and an abandoned-hold lock probe is no longer counted as a byte walk.
- Harden `oxide run`, cleanup, git identity queries, install-path lookups, and config, guidance and describe reads: no launch after a signal or expired budget, bounded stops and waits, no `$HOME` or `GIT_*` steering, no followed links or silent truncation.
- Harden offline seeding and source verification against unsafe inputs.
- Fixed profile-layout `replay`, `oxide outputs plan`, and `oxide outputs status` link-target checks; eliminated redundant marker reads in `check_bound_root`/`validate_selected`/`owned_root` and dead `outputs` re-exports/methods; added `publication_guard` locking to `record_import`; made `pin_record_exists` fail closed on non-`NotFound` errors; and created private registry directories with `DirBuilder::mode(0o700)`.
- Fix integration-seam defects across describe, the store and the lease core: a stale drive mount path is reported absent rather than a mismatched identity, new control directories are owner-only from creation, bounded Cargo and git reads share one deadline and stop their whole process group on timeout, a small stray-scan budget never truncates a call to zero milliseconds and symlinked layout shapes are not followed, seed source verification records Unix seconds, a seeded recipient no longer spends the post-build catalog pass, seed plans with no units are refused, donor reads accept the inert one-use fence on upgraded pools, settle rechecks the writer generation before removing records, a failed program start emits its budget event, status scales capacity by the platform block unit, and a FIFO scratch document cannot block the read. Refresh the vision and workflow knowledge lines these changes made current.
- Clear the admission deadline when `arm_execution` records child start and cap `wait_release_admission` to the 120 s bound when an admission budget exceeds it, propagate `ReleaseDisposition::Deferred` as `budget::Lease::Held` in `finish_released_invocation` and `run_owned_program`, guard all components of `relative` with `Component::Normal` on the profile-member branch of `outputs::program_target`, and update stale `Lost::describe`, `skills/oxide/SKILL.md`, and CLI usage strings.

### Removed
- Removed the historical native-proof apparatus (shared proof supervisor, removable-pool runner, research scripts, `test-*.py` proofs and their Effigy selectors) and the test-only proof hooks they used. Ordinary workspace tests and installer checks remain.
- Removed retired proof-supervisor hooks and their env-driven test controls, the dormant Git seed verifier, the unused `oxide-storage-inventory` binary, the internal `dep_info` decoder and the `offline_seed.py` offline seeder with its `offline-seed:test` selector.
- Removed the dormant one-use workspaces subsystem, including guarded output overrides and multi-root inventory, and retired the pre-Barge pool allocation path. Existing control state stays readable with `one_use_workspaces` as an inert fence.
- Removed retired pre-Barge prune-intent machinery (`Intent`, `IntentPhase`, `RootIdentity`, `GroupRow`, `ReceiptState::Pruning`, `PruneRecord`, `PRUNE_INTENT_POSITION`, `unsettled_for`), overflow-cancellation machinery (`OverflowTag`, `OVERFLOW_RETRY`, `cancelled_overflow`, `MAX_CANCELLED_OVERFLOW`), and the 6-phase in-place whole-target `Migration` journal from `outputs.rs` and `prune.rs`, while retaining read-only recognition of `transition/1|2` whole-target receipts for `status`, `plan`, and `detach` and safe refusal on non-empty historical `intents` or `cancelled_overflow`.
- Retired obsolete and moved knowledge contracts, condensed superseded ruling history, and pruned settled questions.
- Removed `docs/knowledge/retired.toml` and the Northstar retired-concepts check; agents reimplementing retired ideas proved rare enough not to justify the check.
- Retired the Northstar language-quality package: removed the Rust quality profile, deviations and activation files and the `northstar:rust-quality` AGENTS.md block. Workspace lints and normal validation are unchanged.
