# Oxide workflow

This contract states how `oxide` behaves today. The implementation is
`src/bin/oxide/`, built on the lease library in `src/lease/`. Storage ownership
(volumes, roots, holds, pins, eviction and trash) belongs to Barge; see the
[Barge adoption contract](barge-adoption.md). The lease, ledger and eviction
rules, and per-slot accounting, are in [local lease](local-lease.md). Agent guidance lives in
[the oxide skill](../../../skills/oxide/SKILL.md). Release and local install
policy is in [release](release.md).

## Invariants

- Oxide never deletes, moves or rewrites a shared slot, a foreign or unknown
  directory, or a Barge root except through the owning Barge operation, with its
  marker, pin and hold checks.
- Unknown is never success. Unknown writer closure, unknown accounting,
  unreadable state and unconfirmed Git answers hold the lease, refuse the
  operation or leave a checkout unconverted. They never fall through to reuse or
  deletion.
- A running command keeps the pool, root and slot it selected. Nothing switches
  mid-run.
- Oxide never falls back to plain Cargo for a leased build. Escapes are explicit
  and operator-chosen (see [switching](#switching-an-existing-project)).
- Read-only commands (`status`, `pool describe --json`, `outputs plan`) change
  nothing. Live pools, registrations, installed binaries and host settings change
  only through their explicit commands, with owner approval where required.

## Command surface

`oxide` is Cargo with managed storage, profiles and execution. Commands fall
into six classes; the exact lists are in [`cli.rs`](../../../src/bin/oxide/cli.rs).

| Class | Commands | Behaviour |
| --- | --- | --- |
| Modelled | `check`, `test`, `clippy`, `build`, `run` | Profile-aware and leased. Slot chosen by identity and freshness. Unbudgeted, non-joined runs with converted outputs release after a successful snapshot. |
| Building passthrough | `doc`, `bench`, `rustc`, `rustdoc`, `fix`, and every unknown or external subcommand (for example `nextest`, `llvm-cov`) | Cargo's command under a lease, with storage and profile definitions injected. Unknown commands are leased as building passthrough; in `OXIDE_VERBOSE=1` summary output, the strategy uses `tool` unless Oxide recognizes the invocation's execution or build behavior. |
| Plain passthrough | Non-building built-ins such as `fmt`, `tree`, `metadata`, `add`, `update`, `fetch`, `locate-project`, `help`, `package`, `publish`, `install` | Plain Cargo, no lease. |
| Exact passthrough | `deny`, `audit`, `outdated`, `machete` | Oxide replaces itself with the caller's Cargo: same arguments, directory, environment, streams and exit status. No slot, pool, adoption or recipe. |
| Extended built-ins | `init`, `new`, `clean` | Cargo's command plus Oxide's step. See [adoption](#adoption-oxide-init-and-oxide-new) and [clean](#clean). |
| Oxide-owned | `status`, `pool`, `outputs`, `exec`, `targets` | Oxide semantics. `exec` runs a tool that calls Cargo under a lease. `targets` reads [cross-target readiness](#oxide-targets---json). |

Rules:

- Arguments pass through unchanged. `--release` means `--profile release`.
  `--profile quick|debug|release` is Oxide's and is consumed. `--cargo-profile`
  is Cargo's.
- When a leased command (`check`, `build`, `test`, `clippy`, `run`, `doc`,
  `bench`, `nextest`, `exec`) finds no `Cargo.toml` from the working directory
  upward and no `--manifest-path` was given, Oxide reads the covered-workspace
  list from the Git-root `AGENTS.md` managed block (see
  [adoption](#adoption-oxide-init-and-oxide-new)). Exactly one listed workspace
  becomes the implicit manifest, with one line: `oxide: using workspace rust/
  from AGENTS.md`. Several listed workspaces refuse, naming them and an
  example `--manifest-path`. No block or list keeps Cargo's usual "could not
  find `Cargo.toml`" error. An explicit `--manifest-path` and any `Cargo.toml`
  Cargo itself would find always win. Modelled commands, the building
  built-ins and `nextest` receive the implicit manifest as an injected
  `--manifest-path`; `exec` and unknown external tools keep their arguments
  unchanged and receive only the lease identity the implicit manifest selects,
  exactly as with an explicit `exec --manifest-path`. Plain and exact
  passthrough commands are unchanged: Cargo still does its own manifest
  discovery there. `oxide clean --slots` and the checkout-scoped `oxide outputs`
  subcommands (`plan`, `status`, `adopt`, `detach`, `cancel-reservation`)
  resolve the same implicit manifest, and the `outputs` verbs also accept an
  explicit `--manifest-path`. That selects the same checkout a build records:
  `clean --slots` retires its slots and `outputs` reads and writes its receipt
  and links. `oxide outputs prune` is registry-wide and takes no manifest.
- Refused before any effect: `--target-dir`; `--config` keys `build.build-dir`
  or `build.target-dir`; `--config` file paths; a leading `+toolchain`. Use
  `RUSTUP_TOOLCHAIN=<toolchain> oxide` or a `rust-toolchain` file instead.
- Oxide injects storage only through environment variables, because child Cargo
  calls inherit them: `CARGO_BUILD_BUILD_DIR` points at the slot,
  `CARGO_TARGET_DIR` selects [the final output directory](#final-outputs), and
  `CARGO_PROFILE_DEV_*` carry the recipe.
- `oxide <cmd> --help` forwards the caller's whole request to Cargo unchanged —
  `oxide nextest run --help` runs `cargo nextest run --help` — with no storage,
  pool or lease touched. Oxide's own leading budget options are dropped, because
  they are not Cargo's. After `--`, `--help` belongs to the program.
- `oxide --version` (or `-V`) prints Oxide's identity, then Cargo's version. See
  [version identity](#version-identity). `oxide --list` passes straight to Cargo.
- Plain `cargo` still works and builds privately. `oxide status` reports that
  output.

### Barge in-slot execution

For leased commands, non-empty `BARGE_WORK_DIR` and `BARGE_CACHE_DIR`
select direct execution inside a Barge slot. `BARGE_CACHE_DIR` must name an
existing directory. Oxide skips placement and local pool custody, and refuses
an explicit non-local `--platform`.
`CARGO_TARGET_DIR` is `<BARGE_CACHE_DIR>/target`; Cargo's build and target
directory overrides are cleared. A non-empty `BARGE_SHARED_CACHE_DIR` sets
`CARGO_HOME` to its `cargo` child; otherwise the inherited home is kept.
Oxide still applies its profile recipes and wrapper policy, and runs Cargo or
the `exec` tool directly with the execution budget and signal handling. When
compiler-cache mode is `auto` (the default) and
`OXIDE_ALLOW_RUSTC_WRAPPER=1` is not set, Oxide uses its isolated Kache wrapper
with `$BARGE_SHARED_CACHE_DIR/kache` as the shared local store, capped at
`12GiB`. `off` disables it. Activation also requires an existing shared
directory, an executable `kache` on `PATH`, no inherited `KACHE_CONFIG`,
`KACHE_HOST_CONFIG`, `KACHE_SOCKET_PATH`, `KACHE_RUNTIME_DIR` or
`KACHE_CACHE_DIR`, and no `/etc/kache/config.toml`. If any
requirement or directory check fails, Oxide sets `RUSTC_WRAPPER` to the empty
string and continues the build. Kache's target-directory maintenance and seeding
mutators remain disabled.

**One daemon per run on Linux.** Barge's default `runs.isolation: "unit"` stops
a run from connecting to a daemon started outside it, and stops the run's
processes when it ends. A second run that shares the first one's runtime fails
with `control endpoint unavailable: daemon endpoint permission denied`
(oxide#552). So on Linux each run keeps its config, socket, shim and daemon in
`$BARGE_SCRATCH_DIR/kache`, and all runs use the one store. Barge creates that
directory fresh for each run and removes it afterwards, so Oxide never sweeps
another run's runtime. A daemon that outlives its run, as `"none"` allows, exits
when Kache's 15-second check finds its config file gone.

The runtime shared by the whole store still applies off Linux, where Barge does
not isolate runs, when `BARGE_SCRATCH_DIR` names no existing absolute directory,
and when the socket path under it would reach 100 bytes. On Linux that last case
brings back the overlap failure, so keep Barge's run root short: about 40 bytes
or less.

Kache supports several daemons on one store. Its
[CI guide](https://github.com/kunobi-ninja/kache/blob/e3ea9d69554f50b679c3409ddc0f51c2d8a10a52/docs/remote-cache/ci.mdx#L216)
tells concurrent jobs to share a store with separate runtime directories. In
[2.5.1](https://github.com/kunobi-ninja/kache/blob/e3ea9d69554f50b679c3409ddc0f51c2d8a10a52/crates/kache-store/src/store.rs#L3373),
the store's `gc.lock` lets one daemon evict at a time. Eviction rechecks recent
use inside the index write transaction, so another run's restore either keeps the
entry or misses and recompiles. Compile permits are locks in the store too, so
extra daemons don't raise Kache's concurrency limit.

### `oxide exec`: Cargo-wrapping tools

```text
oxide exec [--manifest-path <Cargo.toml>] [--profile quick|debug|release] [--output <member>]… -- <command…>
```

- Oxide's options come before `--`. The command after it is kept exactly,
  spawned without a shell, and keeps the working directory.
- `--profile` chooses the recipe and slot only. The tool still chooses its own
  dev or release build, and Oxide does not rewrite its flags.
- Final outputs go to `<workspace>/target`, or to the profile member links in a
  converted checkout. `--output` declares the tool's complete member set. Without
  it, the set derives from the checkout's committed output receipt. A tool that
  passes its own `--target` needs the matching `<triple>/debug` or
  `<triple>/release` declaration. Direct Cargo test runs without an output
  declaration or storage override use the [slot's test target](#final-outputs).
- The tool leads a recorded process group. The lease is held until the leader
  exits and the group is empty. Ctrl-C and termination signals (INT, TERM, HUP,
  QUIT) are forwarded to the group, and the group is continued after them so a
  stopped member acts on the signal.
- Exit code: the tool's, or 128 plus the signal. `127` means not found and `126`
  means it could not start.
- A terminal standard input is replaced by `/dev/null`. Interactive prompts are
  not supported.
- On macOS and Linux, an independent `exec` yields its startup permit once the
  tool's process group is recorded. Nested Oxide builds borrow a shared host permit
  on demand. A nested `exec` passes that capability through to its children
  or uses an already-active outer build permit. Direct Cargo calls have no
  permit handshake.
- `oxide status` shows the holder as `exec <program>` and distinguishes
  a yielded slot from one with a borrowed host build permit.
- The contract is cooperative. A tool that sets `CARGO_TARGET_DIR` or
  `--target-dir` moves only its final outputs. A tool that sets its own build
  directory, changes workspace or toolchain, or daemonizes with `setsid` escapes
  storage custody, and Oxide makes no crash-closure claim for it.

### Version identity

`oxide --version` prints the package identity, a build line and a provenance
line. An installer-stamped build (`OXIDE_BUILD_PIN` and `OXIDE_BUILD_INSTANCE`)
carries the authenticated source pin and a per-build instance. Provenance is
`verified` only when the newest receipt under this account's
`~/.local/state/oxide/install/` names the running executable, with the same pin
and instance, and matching size and SHA-256. Otherwise the line says `unverified`
with the reason. The binary digest and the receipt digest are reported under
separate labels.

A published release build carries a separate release stamp: `OXIDE_RELEASE_PIN`
(the commit the requested release tag resolves to) and `OXIDE_RELEASE_TAG`. Only
`.github/workflows/release-binaries.yml` sets them. The build line names the
commit and tag, and provenance says the build is a published release artifact to
check against the release's `SHA256SUMS.txt`, not verified locally. A release
stamp never reports `verified` and never matches an install receipt. An installer
stamp wins if both are present. A build with neither says `unknown`.

The hidden `__oxide-build-identity` probe reports only the installer stamp. A
release-stamped binary reports `null` for both fields, so the installer refuses
it as it refuses an unstamped build, and the installer's checks are unchanged.

## Profiles and strategies

| Profile | Intent | Recipe |
| --- | --- | --- |
| `quick` (default) | Fastest feedback | Line-table debug info for every unit (`CARGO_PROFILE_DEV_DEBUG=line-tables-only`). |
| `debug` | Debugger session | Full debug info for every unit, including build scripts. |
| `release` (or `--release`) | Production shape | The project's own `release` profile. |

- `quick` and `debug` tune Cargo's `dev` profile through environment variables
  on every leased Cargo process. No `Cargo.toml` or machine configuration
  changes. Final binaries land in `target/debug/` as with plain Cargo, and the
  latest build wins. `quick` clears the build-override debug setting, so an
  outer `debug` setting never reaches a nested quick build. Dependencies keep
  line tables under default `quick`.
- `--no-dep-debug` is an opt-in `quick` recipe. Oxide consumes the flag and
  passes `--config 'profile.dev.package."*".debug=0'` to the Cargo build
  command before any `--`. `run` applies it to its build step. For Cargo
  subcommands implemented by external tools, the tool must accept and apply
  the forwarded `--config`. Workspace line tables stay available while
  dependency source locations can be lost. See the
  [Cargo profile contract](stable-cargo-profiles.md#quick-without-dependency-debug-information)
  for the override's scope and debugging tradeoff.
- The opt-in has a distinct slot recipe key. `debug`, `release` and
  `exec` refuse `--no-dep-debug` before a lease. Cargo
  has no environment override for this setting that `exec` could pass to the
  tool. Help forwards without the Oxide flag and takes no lease.
- Oxide keeps this `dev` environment recipe for `--profile debug` on Cargo
  1.100.0 (`3acc79c0c`) as well as on older verified Cargo releases (such as
  1.97.1). Verified on `cargo 1.100.0` vs `cargo 1.97.1`:
  - Cargo 1.97.1 and 1.98.1 reject `--profile debug` as a reserved name.
  - Cargo 1.99.1 and 1.100.0 accept `--profile debug` and write to
    `target/debug/`, but Cargo's native `debug` profile inherits `dev`
    (`dir-name = "debug"`): it still omits debuginfo on build scripts
    (`build-override`) unless `CARGO_PROFILE_*_BUILD_OVERRIDE_DEBUG=full` is
    set, inherits `[profile.dev]` or `CARGO_PROFILE_DEV_*` overrides unless
    `CARGO_PROFILE_DEBUG_*` overrides them, bypasses `[profile.test]` on
    `cargo test --profile debug`, and is not selected by `oxide exec --profile
    debug` tools that invoke Cargo without `--profile debug`.
  - Keeping the `dev` environment recipe (`CARGO_PROFILE_DEV_DEBUG=full` and
    `CARGO_PROFILE_DEV_BUILD_OVERRIDE_DEBUG=full`) preserves `target/debug/`
    placement, full debuginfo on workspace, dependency and build-script units,
    `[profile.test]` inheritance, `oxide exec --profile debug`, and uniform
    compatibility across Cargo 1.95.0–1.100.0.
- `test` inherits the recipe. `bench` keeps its release-based default. An
  explicit quick or debug `bench`, including `bench --no-dep-debug`, passes
  `--profile dev`.
- External tools receive the default quick recipe through the inherited `dev`
  settings. Use `oxide nextest run` for that.
- A building `nextest` invocation Oxide can see shares the slot class with
  `oxide test` under the same profile: `oxide nextest run|list|archive`
  (directly, with global options before the subcommand, or as
  `oxide exec -- cargo nextest …`) with no `--cargo-profile`, or with
  `--cargo-profile dev|test|release|bench`, `-r`/`--release` (which selects
  the release profile), resolves the effective incremental setting the same
  way `test` does (the same `--config`, config-file and environment layers,
  with `CARGO_INCREMENTAL` winning). The nextest profile
  (`--profile`/`-P` or `NEXTEST_PROFILE`) and the nextest config files
  (`--config-file`, `--user-config-file`, `--tool-config-file`) never change
  the slot: they select test-execution settings only, because nextest's
  repository-configuration schema has no Cargo build setting — its profile
  keys cover filters, timeouts, retries, thread counts, reporting, archive
  includes, scripts and test groups, and the build is chosen by
  `--cargo-profile` alone (oxide#491). A run that selects configuration
  Oxide cannot model keeps the unknown-setting slot: `--cargo-profile`
  naming any other profile, or `--release` combined with `--cargo-profile`.
  Every other external tool keeps its unknown-setting slot.
- Cargo's own `--profile debug` is not Oxide's `debug`. A tool argument such as
  `--cargo-profile debug` passes through and selects Cargo's profile. On Cargo
  1.97.1 and 1.98.1 Cargo itself rejects `--profile debug`; on Cargo 1.99.1 and
  1.100.0 Cargo's `debug` profile inherits `dev`, so under Oxide's default
  `quick` recipe it receives `CARGO_PROFILE_DEV_DEBUG=line-tables-only` unless
  `CARGO_PROFILE_DEBUG_*` or `[profile.debug]` sets otherwise.

- No alternative run strategy is selected. `run` builds with the recipe and then
  executes the program. `test` keeps normal test semantics. Oxide never retries
  a failed program under another strategy.
- `run` resolves its binary as `cargo run` does: `--bin`, `--example`, then
  `default-run` or the only binary. Several candidates refuse with Cargo's error,
  before any lease.
- `run` gives the program the environment `cargo run` gives it: `CARGO` (the
  Cargo Oxide itself runs, resolved on `PATH`), `CARGO_MANIFEST_DIR`,
  `CARGO_MANIFEST_PATH`, every `CARGO_PKG_*` fact of its package (read from
  Cargo's own metadata, so workspace inheritance is resolved), and the loader's
  search path — the program's directory, its `deps`, the toolchain's
  `target-libdir` and `sysroot/lib`, then the caller's own
  `DYLD_FALLBACK_LIBRARY_PATH` or `LD_LIBRARY_PATH`, or the loader's default.
  Each post-build metadata and toolchain query has a separate ten-second
  limit with bounded stop and cleanup. If package facts cannot be read, Oxide
  warns and runs the program with the other environment fields it could set.
  If the toolchain query fails, the search path omits its library directories.
- `run` needs Cargo's JSON to find the program, so `--message-format` takes a
  json variant (`json`, `json-render-diagnostics`, `json-diagnostic-short`,
  `json-diagnostic-rendered-ansi`): the caller's variant is forwarded as given
  and its messages are printed, and a human format refuses by name. With no
  caller format Oxide asks for `json-render-diagnostics` and prints nothing.

## Slots and admission

At the project slot cap, Oxide first prefers taking over an idle compatible slot (same repository identity and compatibility key, trusted compile origin, free record lock and free Barge hold) from another checkout instead of evicting and rebuilding cold (oxide#438). When no eligible compatible idle slot can be reused and eviction is needed, Oxide prefers idle slots whose recorded checkout is positively absent, then other idle slots, using least-recently-used order within each tier. It checks a bounded candidate set outside admission; missing checkout records and errors other than not-found remain in the latter tier.

### Identity and compatibility key

- **Repository identity:** the Git root commit(s) plus the workspace path inside
  the repository. Worktrees, clones and forks of one repository match. A shallow
  clone without its root commit falls back to the normalised `origin` URL.
  Outside Git, the canonical workspace root is used, with no cross-checkout reuse.
- **Slot key:** the repository identity digest; recipe (`quick:dev-recipe-2`,
  `debug:dev-recipe-2`, `release`, or `quick:dev-recipe-2:no-dep-debug`);
  for a [`--glibc` build](#cross-builds), the glibc floor and the zig and
  cargo-zigbuild versions; digest of `rustc -vV` from `RUSTC` or `rustc` in the
  caller's working directory; explicit target, else `CARGO_BUILD_TARGET`, else the compiler's
  host; the `default` codegen backend; output destination facts; and the
  effective incremental discriminator. Oxide does not select or pin a
  toolchain. `rustup` does.
- **Test sharing:** the destination facts also carry a marker for a command that
  shares a slot with leased tests (see [final outputs](#final-outputs)). Slots
  keyed before the marker existed never match, so the first such command after
  an upgrade starts one cold slot.
- **Incremental:** `CARGO_INCREMENTAL`, then Cargo's build and profile
  configuration, determines the setting. The recipe default has an empty
  discriminator; the opposite setting and an unknown setting have separate
  discriminators. A modelable building `nextest` invocation (`run`, `list`
  or `archive`, with any nextest profile or config file) resolves like
  `test`, so it agrees with check and clippy when the effective test and dev
  settings agree. A genuine difference or an unmodelled external tool stays
  separate.
- **Destination:** an unconverted or detached checkout adds no destination.
  An owned whole-target root keys its nonce, kind, path, volume and generation;
  a profile layout keys those facts and each declared member, or `real` plus
  the member for a local directory. Permanent mode auto-adopts eligible fresh
  checkouts on other volumes before keying, giving each checkout its own owned
  root, nonce and generation. Thus these checkouts do not share keys. For a
  default profile layout, check and clippy declare `debug`, while an `exec`
  without explicit outputs derives all receipt members, typically `debug` and
  `release`; their keys differ even in the same checkout. This preserves the
  binding between a slot and its output root. A different key never shares
  intermediates.
- **Diagnosis:** `OXIDE_SLOT_KEY_DEBUG=1` prints one JSON breakdown to stderr
  when a leased command computes its key. It includes checkout and destination
  paths and the exact `rustc -vV` output. It does not alter the key.

### Slots and layout

- New slots are single-level Barge roots at
  `slots/<label>-<profile>-<16-hex>`. The label is the sanitised last segment
  of `origin`, else the repository directory name; the profile is the
  command's profile; the 16-hex id is Barge's root id. Legacy `slots/<n>` and
  nested `slots/<folder>/<profile>-<n>` directories are never renamed or moved.
  Cargo records absolute paths in them. A ledger without a directory field
  works unchanged.
- Eviction removes only the slot directory. Project folders are left in place.
- A slot holds Cargo's build directory, the child temporary directory (see
  [temporary files](#child-temporary-files)) and the slot's
  compile origin record.

### Choosing a slot and waiting

Before taking a slot (outside the admission lock), Oxide checks whether the
resolved Cargo home's `<CARGO_HOME>/.package-cache` lock is held exclusively.
If it is, the command waits without holding a slot or admission lock (a
`--platform`-placed local fallback retains its reserved host permit until it
finishes or gives up), printing a line naming the lock, its holders, the wait
age and short recovery guidance (kept separate from Oxide's slot-queue wording
so Cargo's lock is clearly distinguished), repeating when the processes change
(at most every 5 s) or every 30 s. An admission deadline bounds the wait; without
one it ends after 120 s behind the same holder or 10 minutes in all (see
[Limits and progress](#limits-and-progress)). Signals interrupt it. If an
admission budget expires while the lock remains exclusively held, Oxide prints
the holder report, emits the `admission_deadline` budget outcome and exits 124
without leasing a slot; an unbudgeted expiry fails with exit 1 and the holder
report. An admission budget that expires during preparation, before this wait
is reached, ends with the generic admission stop instead: no holder report is
printed because the wait never began. The freshness probe and an in-slot
`Watch` cover the race where Cargo acquires the lock after the pre-lease check
(see
[Cargo's package-cache lock](#cargos-package-cache-lock)).

When ticket registration or slot preparation keeps racing pool or queue changes
for 120 seconds, an unbudgeted command yields and retries. Once registered it
keeps its FIFO ticket. Registration and preparation share three yields per
command; a fourth such attempt fails rather than livelock. This includes
preparation at the host permit limit. A budgeted command retains the 120-second
backstop and fails sooner if its admission budget expires. Signals interrupt
both paths.

1. Among this checkout's idle compatible slots, prefer the one with the most
   recent successful run of this graph or a plain build whose dependency units
   the test can reuse.
   The graph fingerprint covers the manifest and package selection, features,
   requested targets, selected Cargo units, command class (build/run, test,
   check/clippy) and recipe. A test can borrow a newer build's slot when
   the package selection, features, targets and recipe match and the slot
   key allows sharing. This keeps a test using the recently built dependencies
   even when an older slot ran the exact test graph. If no graph matches or the
   preferred slot's record lock or Barge hold is unavailable, Oxide tries this
   checkout's most recently used idle compatible slot.
   For a checkout-publishing build or run, an idle slot with build/run history
   accepts the package selection of its latest successful build/run. Other
   publishing selections can claim another slot, even when an older build in
   that slot used their graph. Binary and feature variants of the same package
   selection can still share an idle slot.
2. Another checkout's idle compatible slot with a trusted compile origin, free
   record lock and free Barge hold, after the [freshness gate](#cross-checkout-freshness)
   reconciles it. Positively orphaned checkouts are preferred first (most
   recently used among orphans); among live checkouts, at the project cap Oxide
   prefers the least-recently-used compatible slot (reusing the coldest slot
   instead of evicting it and rebuilding cold while preserving active checkouts'
   affinity), and below the cap prefers the most-recently-used slot. A per-slot
   freshness refusal unshares that slot and tries remaining compatible idle
   slots before falling back to a new slot or cap replacement. Unsharing puts
   back both the control record's checkout and the pool ledger's recorded
   workspace, so a refused try never hides a deleted worktree's slot from the
   orphan-first eviction order. A freshness
   probe that waits on the package-cache lock is the exception: behind a long
   holder it gives the slot back unrefused and waits before leasing again, and at
   the wait's limit it ends the command with the lock report (see
   [Cargo's package-cache lock](#cargos-package-cache-lock)).
3. For a local `build` or the build phase of `run` publishing the same
   checkout artifact directories (profile and target), wait for a compatible
   slot in this checkout whose current writer publishes there with the same
   graph fingerprint. This includes a matching first build before the slot
   has graph history. If several writers qualify, prefer the most recently
   completed matching graph, then slot recency. Other graphs follow ordinary
   slot selection and can still queue at Cargo's artifact lock. This avoids
   merging their intermediate directories just because they publish to the
   same checkout. For example, Cargo reruns a shared native build script
   when `CFLAGS` changes while keeping that script's unit directory.
   The wait names the slot. At expiry, resume ordinary slot selection. A
   budgeted command spends at most half its remaining admission window on
   this preference, leaving the rest for fallback. An unbudgeted command
   waits up to 120 seconds.
4. A new slot, within the caps and the soft budget.
5. Otherwise wait in FIFO order among unblocked commands (commands blocked on a
   per-checkout or per-slot wait step aside so unrelated checkouts do not
   head-of-line block), or evict an idle slot of the project.

Graph history is advisory. Each slot keeps up to eight successful selections
for its recorded checkout in a bounded, independently versioned sidecar. A
missing, unreadable or stale sidecar leaves the slot eligible under the
ordinary order. The record lock, Barge hold, and freshness gate still decide
whether Oxide can use a slot that matches the selection.

- **Second-slot rule:** a busy slot of the same key in the same checkout — or a
  ledger-idle slot whose Barge root hold is still held by another process (for
  example, a lingering child that kept the inherited descriptor) — is never
  reused, released, evicted or relabelled while held. The artifact-writer wait
  uses the ordinary idle grant once the slot is free. A lease-bound advisory
  marker identifies the active writer's output directories and graph.
  Commands without a matching marker follow ordinary admission. This includes
  remote runs, explicit output declarations, cross builds through zigbuild, and
  tests.
  Leased tests can compile and run in parallel with checkout builds because
  they publish their binaries into their own slot.
- **Caps:** a project holds at most 12 slots (`PROJECT_SLOT_CAP`). At the cap,
  Oxide first reuses an eligible idle compatible slot from another checkout
  (preferring orphaned checkouts, then LRU live checkouts); only when no
  compatible idle slot can be reused is an idle unheld slot of that project
  evicted whole. The pool holds at most 256 slots (`MAX_SLOTS`).
- **Host-wide active builds:** `OXIDE_MAX_ACTIVE`, or `[pool] max_active` in the
  config file, sets an integer from 1 to 32. Without either, macOS uses
  `min(4, max(2, floor(physical_cores / 4)))` from `hw.physicalcpu`. Other
  platforms, and any failed or implausible query, use 2. The count covers
  commands in both the internal and the removable pool. Lowering the limit leaves
  running commands alone. On macOS and Linux, a nested leased Oxide command
  shares the outer command's permit through its [session broker](session-broker.md).
  A build under a yielded `exec` competes for the permit after slot admission.
  The joined slot follows the same custody rules and counts against storage
  caps as usual.
- **Waiting:** unblocked waiters competing for the host-wide active-build limit
  wait in strict FIFO order. Waiters blocked only on a per-checkout or per-slot
  condition (a checkout clean barrier, project cap, uncertain interrupted slot,
  Barge-held slot, checkout artifact writer, or capacity with a busy checkout
  slot) keep their ticket
  without head-of-line blocking unrelated checkouts behind them when active
  builds are below the host limit. A waiting command prints `oxide: waiting for …`
  (naming the artifact writer's or Barge-held slot when applicable). A
  changed reason is printed up to eight times, then one notice says later changes
  are omitted. Ctrl-C cancels with exit 130. Do not kill a waiting command or
  fall back to `cargo`. Wait totals use a monotonic clock and are attributed to
  the last exclusive reason. They are approximate observations.
- **What a wait covers:** a waiting slot command rechecks every 200 ms. Host
  waiters behind a live, unblocked ticket read the queue without taking the
  admission lock. The first eligible ticket can recover capacity from a dead
  build before competing for admission. Slot, placement and broker grants
  verify the current control files and check FIFO order and permit-marker
  notifications under admission. `waited` sums the sleeps after blocked
  polls. [Phase timing](#phase-timing) shows poll work, lock waits and nested
  permit waits separately.
- **Slot preparation:** selection, sizing, speculative Barge roots and holds,
  and the census of waiters and active records use snapshots outside admission.
  An uncontended command with no live unblocked wait tickets attempts a direct
  claim without writing a ticket to control state, falling back to FIFO ticket
  registration on any live unblocked ticket, wait condition or churn; when a
  registered ticket is granted, it is removed in the same control write that
  publishes the lease. The claim checks the control file identities, FIFO position and
  selected record locks before publishing. Paired pools verify both control
  files. A concurrent control or ledger change restarts preparation. The pool
  lock protects the selection and ledger grant across the claim. If admission
  is busy or a return has announced priority, the claim drops the pool lock
  before retrying. See the [local lease contract](local-lease.md#admission-observations-oxide317).
- **Returning a slot:** after writer closure, Oxide samples the slot under
  its own hold before taking admission (running the read-only release walk
  concurrently with the removable volume flush when on a removable pool, and
  discarding the size if the flush fails). It settles its own ledger row under
  the pool lock (without scanning or reconciling other slots' holds, roots or
  pending evictions) and makes that durable. Admission then covers only the
  renames that publish the origin and the idle record, with a successful
  removable flush in the same control save. The slot stays fenced until those
  are durable too. The return records the size only if
  the lease generation and root identity still match. An incomplete or stale
  result leaves the size unknown. Automatic crash recovery returns the slot
  with an unknown size for later fresh-slot accounting.
- **Idle polls write nothing:** a blocked poll replaces the control document
  only when the poll changed it.
- **Slow disks:** a command syncs its control and ledger files with the
  admission and pool locks free, so a stuck sync delays that command and not the
  others. It checks under the lock that nobody else wrote first, and prepares
  again if they did. See [disk syncs and locks](local-lease.md#disk-syncs-and-locks).
- A command that waited prints `oxide: waited …; slot ready` after its final
  freshness check, before Cargo or the tool starts.

### Time budgets

Leased commands (`check`, `build`, `test`, `clippy`, `run`, `doc`, `bench`, the
other building built-ins, `exec` and external subcommands) accept opt-in budgets:

```bash
oxide test --execution-budget 90s
oxide check --admission-budget 45s --execution-budget 300s
oxide run --execution-budget 120s
oxide exec --execution-budget 300s -- npm run tauri build
```

- `--admission-budget` covers everything before the child starts, including
  preparation, slot and permit waits, and the freshness gate. Expiry starts
  nothing and exits 124.
- Returning a slot takes priority over new admission attempts and waits for
  admission without a deadline. After five seconds it reports the wait, then
  sleeps in the kernel until it can take the lock. Unsharing, discarding and
  removing a queue entry keep a 120 s lock bound, which leaves out the time
  their own disk syncs take. These operations can finish
  after the admission window ends, so an admission expiry can still return
  its slot and exit 124.
- `--execution-budget` starts when the child is observed to start. It covers
  compilation, Cargo locks, tests, output drain and closeout. Expiry stops the
  owned process group (TERM, a grace period, then KILL) and exits 125. A child's
  own 124 or 125 is still that child's exit.
- A child that starts after the admission deadline is reported as late, stopped
  at once, and exits 124.
- A bounded `run` keeps its lease through the program, under one cumulative
  window.
- `--budget-events <fd>` writes newline JSON records to a non-blocking pipe. A
  lost stream makes the run unknown, never a typed success.
- On macOS and Linux, a nested leased command uses the tighter of its own
  budget and the outer execution time still available at each phase. Admission consumes
  that same outer interval. An exhausted interval refuses before slot
  acquisition with exit 124. Budgets do not cover kernel-blocking operations,
  a `setsid` escapee, or sleep time on macOS.
- Accepted durations are whole milliseconds or seconds (`30s`, `1500ms`), at
  most seven days. Invalid or duplicate options refuse before any effect.

### Phase timing

`OXIDE_TIMING=1` makes a command that can take a lease (modelled, building or
`exec`) print one extra stderr line when it ends (before a `run` replaces itself
with the program), including one that ran remotely or stopped before its lease.
Without it, output is unchanged. Other commands print nothing. Nested commands
inherit the variable and print their own lines; `pid` tells them apart.

```text
oxide: timing {"v":1,"build":{"version":…,"source_pin":…},"pid":…,"wall_ms":…,"phases_ms":{…},"attempts":{…},"lock_waits":{…}}
```

`build` names the binary that produced the line, so a run that swaps binaries
between commands (an install, or a rebuilt hand-off) is visible per record.
`version` is the package version `oxide --version` prints. `source_pin` is the
full commit its compiled-in stamp names: the installer's source pin when the
build carries one, otherwise a release build's release commit, otherwise
`null`. Only the compiled-in stamp is read: no install receipt, no filesystem
and no `git`, so the field costs nothing measurable and proves nothing; check
`oxide --version` for provenance. The field is additive, so `v` stays `1`.

`wall_ms` runs from process creation (macOS; from the start of `main`
elsewhere) to the line. Every phase is listed, and they add up to `wall_ms`:
time belongs to the innermost phase open on the command's own thread. Work on
other threads counts only while the command waits for it.

| Phase | Time spent |
| --- | --- |
| `startup` | Process creation to `main`. Zero off macOS. After a hand-off it includes the older binary's time. |
| `front_door` | Option checks, budgets and signal handlers. |
| `session` | Joining and leaving an outer session, and setting up and closing the child's [session broker](session-broker.md). |
| `handoff` | The [installed-binary hand-off](#installed-binary-hand-off) check. |
| `placement` | [Platform placement](#platform-runs), and a remote run. |
| `store_open` | Config, pool open and drive selection, including the Time Machine check. |
| `removable_declare` | Declaring or verifying the registered removable Barge area under paired publication guards during drive selection. |
| `workspace` | Cargo, `rustc` and Git queries that identify the slot. |
| `outputs` | [Final output](#final-outputs) planning, reservation and binding. |
| `queue` | Sleeping behind earlier waiting commands. |
| `host_limit` | Sleeping on the host-wide active-build limit. |
| `other_wait` | Sleeping on any other wait reason. |
| `permit_borrow` | A nested command waiting for the outer host permit. |
| `admission_lock` | Waiting for an admission, internal admission or checkout binding lock, during polls too. |
| `pool_lock` | Waiting for the pool lock. |
| `pool_open` | Opening the pool under its lock, with reconciliation. |
| `admission_poll` | Work of blocked polls, without their lock waits and pool opens. |
| `lease` | Taking the ticket, the granted poll, and slot lease and adoption. |
| `slot_sizing` | Walking slot contents for release or fresh-slot accounting with admission and pool locks free. |
| `freshness` | The [freshness gate](#cross-checkout-freshness), before and after Cargo. |
| `child_setup` | Child environment, temporary directory and the records written around the start. |
| `spawn`, `child`, `group_closure` | Starting the child, until its leader exits, and until its group is empty. |
| `program` | A `run` program that keeps the lease. A released run reports timing before it launches the program. |
| `prune` | [Stale-unit pruning](#stale-unit-pruning-layout-v2). |
| `trash` | Barge reserve pruning and non-blocking hand-off of evicted-slot trash to the detached settle worker. |
| `flush` | The removable volume flush. |
| `release` | Releasing the slot and its Barge hold, outside the finer ledger and control sub-phases. |
| `release_ledger` | Settling the releasing slot's ledger row, rank and prepared size, with its disk syncs. |
| `release_control` | Recording a flush outcome, compile origin and idle control state, with the admission lock and disk syncs. |
| `closeout` | Other work after the child, such as the summary. |
| `other` | Anything outside the phases above. Normally near zero. |

- `attempts` counts polls (`total`, `blocked`). `blocked_ms` is the whole length
  of the blocked ones, so it overlaps the lock and pool phases.
- `lock_waits` counts timed acquisition attempts and reports the longest
  wait for `admission_lock` and `pool_lock`.
  `admission_lock_holds` gives the front door's actual admission-lock
  acquisitions, their total hold time and the longest hold. A hold runs from
  acquisition to release, never from the start of the wait for it; the wait is
  reported only under `lock_waits` and the `admission` lock wait.
- `OXIDE_TIMING=trace` adds `admission_lock_trace`. Each interval contains
  device and inode, then wait start, acquisition and release in host-monotonic
  nanoseconds. Match by device and inode to compare a wait with concurrent
  holds in other traced processes. The trace caps recorded intervals at
  4,096 per command and reports omissions.
- The summary's `waited` total is `queue + host_limit + other_wait`, and its
  per-reason figures follow the same split. With budget events, `oxide:
  admission queue wait <n> ns` is `queue + host_limit`.
- With `OXIDE_VERBOSE=1`, the summary's `pool lock <n> ms` is how long the pool
  lock was **held**, not the wait in `pool_lock`.
- The budget events' `admission_elapsed_ms` starts when budgets are installed
  (early in `front_door`) and, on the start record, ends when the child is
  observed to start. Between those same points, the timing line's `admission`
  object reports elapsed time, queue sleeps, other waits, lock waits, work
  and admission-lock holds. Work is elapsed time less the recorded waits.

## What one command does (local executor)

1. Resolve the workspace, identity, profile, recipe and toolchain. Help requests,
   `clean`, `init`, `new` and passthrough classes take no lease.
2. Before leasing a slot, check `<CARGO_HOME>/.package-cache` outside the
   admission lock and wait without a slot if it is held exclusively; then lease
   a slot as above, printing wait reasons as they change.
3. Run the freshness gate when the slot's compile origin differs from this
   checkout.
4. Run Cargo as the leader of a new process group, with the build directory on
   the slot, the target directory at `<checkout>/target`, the recipe variables,
   a managed Kache wrapper or `RUSTC_WRAPPER=""` (see [inherited wrapper](#inherited-rustc-wrapper)),
   and the temporary-directory choice. On macOS and Linux the child also
   receives the session broker endpoint and token.
5. After the Cargo group closes, an unbudgeted, non-joined `run` with converted
   outputs snapshots the executable, releases the lease, then starts the
   program. Other commands can reuse the slot while it runs. `argv[0]` stays
   at the original executable path. `current_exe()` names the private
   snapshot instead of `target/<profile>/<bin>`. The snapshot also includes
   top-level executable files and shared libraries (`.dylib`, `.dll`, `.so`
   and versioned `.so` files) alongside the selected binary. Preparation is
   bounded to 4,096 directory entries, 256 files, 2 GiB of logical file size
   and a 10-second checked deadline; filesystem calls can exceed that deadline.
   Copies use filesystem clones when available. Other assets and subdirectories
   are not included; use `--execution-budget <duration>` to run from the
   original path when those are needed. The snapshot and any run-owned temp
   live in the private `runs` directory under Oxide's state root. Oxide removes
   both when the program group exits. Each new snapshot sweeps leftovers whose
   program groups are gone.
   Nested commands started by the released program acquire their own permits.
   If snapshot preparation fails, Oxide warns and runs the original executable
   while keeping the lease through program execution.
   Runs with a budget or joined membership keep their existing custody.
   An unconverted run uses the checkout target directly and keeps the lease
   if it needs the slot's temporary directory. `test` holds the lease through
   execution. Reuse never skips tests.
6. When the group is empty, record the compile origin, run bounded stale-unit
   pruning on warm layout-v2 slots after a clean build while still holding the
   slot's exclusive Barge hold and release the lease. Any [evicted slot's
   trash](local-lease.md#deferred-eviction-oxide324) is handed off to a detached
   worker without delaying exit, so neither this command nor any other build
   waits for deletion. Print a short, visually separated summary starting with
   `oxide:` at column 0 (colour applies only to subsequent fields so `^oxide`
   remains greppable): profile, slot and warmth, elapsed time, wait duration
   when significant, compiler cache by name, and outputs location only when
   outputs go somewhere other than `target/` (plus any warnings, refusals,
   errors or actionable cache/freshness/temp-fallback notices). Colour follows
   standard stderr rules: `NO_COLOR` disables colour even when forced,
   `CLICOLOR_FORCE=1` (even if `CARGO_TERM_COLOR=never` is also set) or
   `CARGO_TERM_COLOR=always` forces it, and otherwise colour is enabled only
   when stderr is a terminal.
   `OXIDE_VERBOSE=1` prints internal details (strategy, slot size, soft budget,
   pool backend and mode, full paths, temp source, flush timings and pool-lock
   hold diagnostics). The verbose strategy is `build+execute` for Cargo
   `run`, `test` and `bench`, `exec`, `nextest run`/`r`, `llvm-cov`'s default,
   `test`, `run` and `nextest`, and `miri run`/`test`; `build` for known
   compilation commands and reporting commands such as `nextest list` and
   `nextest archive`, and `llvm-cov report`/`show`; and `tool` for
   unclassified leased tools.
   `OXIDE_TRACE_RELEASE=1` adds phase lines on stderr for closeout diagnosis.

## Cross builds

`oxide build --target <triple>` uses a local lease by default. Outputs are at
`target/<triple>/<profile>`. A [platform build](#returning-build-artifacts) can
return those files from a Barge machine.

### The `--glibc` recipe

- `--glibc <major.minor>` is Oxide's, on `build` only, with exactly one
  `*-linux-gnu` `--target`. `run` and every other modelled command or building
  built-in refuse it before any effect. An external subcommand keeps its own
  `--glibc`.
- Cargo runs as `cargo zigbuild` with `--target <triple>.<x.y>`. Output
  placement, the slot key's target and output receipts use the plain triple.
- The floor, the zig version and the cargo-zigbuild version are one recipe
  identity. It is part of the slot key, so a zigbuild slot is never shared with
  a plain build or another floor. It is also `KACHE_KEY_SALT`: Kache's key
  leaves out the linker path, where the floor lives, and without the salt it can
  restore another floor's executable. Each new identity therefore builds cold,
  host build scripts and procedural macros included.
- zig is `CARGO_ZIGBUILD_ZIG_PATH`, else `zig` on `PATH`. Oxide pins it for
  cargo-zigbuild, which would otherwise prefer `python -m ziglang`.
- The recipe sets `CARGO_ZIGBUILD_CACHE_DIR` and `ZIG_GLOBAL_CACHE_DIR` to
  persistent directories inside the held slot. Barge runs use its per-slot
  cache. This keeps cargo-zigbuild's in-place wrapper writes apart across
  slots, without changing the build's XDG cache.
- `oxide exec -- cargo zigbuild` and `oxide zigbuild` are ordinary leased tools.
  Explicit GNU targets with floors partition Kache by the complete target list.
  If targets are implicit, lack a floor, or arguments are ambiguous or not
  recognized, Oxide bypasses the rustc wrapper. These tools do not get the
  `--glibc` recipe's separate slot identity.

### Readiness before a lease

`oxide build` with a plain-triple `--target` checks readiness before it opens a
pool or takes a slot, and refuses with exit 1, naming each missing item and its
fix. Nothing is installed; the `rustc` queries run with
`RUSTUP_AUTO_INSTALL=0`.

- The compiler is `RUSTC`, else `CARGO_BUILD_RUSTC`, else `rustc`, in the
  inherited directory and environment, so rustup honours `RUSTUP_TOOLCHAIN`,
  overrides and `rust-toolchain.toml` as the build would. `--manifest-path`
  moves none of them.
- The target is installed when its `target-libdir` holds `libcore`. The check is
  skipped where a build may supply its own: a nightly or dev compiler,
  `RUSTC_BOOTSTRAP`, or `--sysroot` in `RUSTFLAGS`. Without `--glibc`, a query
  that cannot answer is left for Cargo to report; with it, Oxide refuses.
- With `--glibc`, zig and cargo-zigbuild must also be found and report a
  version. cargo-zigbuild is searched for as Cargo does: `$CARGO_HOME/bin`
  first when `PATH` does not name it. `CARGO_TARGET_<TRIPLE>_LINKER` must be
  unset, because cargo-zigbuild would keep that linker and drop the floor.
- The recipe creates and probes both tool cache directories before Cargo
  starts. Remote build preparation probes the same Barge slot cache before
  fetching; local builds probe the selected cache after taking its slot.
- JSON target specifications, target paths, `CARGO_BUILD_TARGET` alone and
  commands other than `build` are not checked.

### `oxide targets --json`

An inspection command: no pool, lock, lease, session or install. Inside a Barge
slot it creates and probes the recipe's tool caches; outside one it reads only,
because the local cache is selected after acquiring a slot. Run it from the
directory the build would run in. The shape is versioned as `oxide.targets/1`; a
change that removes or redefines a field changes the version, and consumers
ignore fields they do not know.

```json
{
  "schema": "oxide.targets/1",
  "toolchain": {
    "name": "1.100.0-aarch64-apple-darwin",
    "release": "1.100.0",
    "host": "aarch64-apple-darwin",
    "sysroot": "/Users/me/.rustup/toolchains/1.100.0-aarch64-apple-darwin"
  },
  "targets": ["aarch64-apple-darwin", "aarch64-unknown-linux-gnu"],
  "zigbuild": {
    "available": true,
    "zig": {"path": "/opt/homebrew/bin/zig", "version": "0.17.1"},
    "cargo_zigbuild": {"path": "/opt/homebrew/bin/cargo-zigbuild", "version": "0.24.1"},
    "targets": ["aarch64-unknown-linux-gnu"],
    "missing": []
  }
}
```

- `toolchain.name` is the rustup toolchain, or `null` when the sysroot is not
  one rustup installed.
- `targets` lists, sorted, every target whose standard library the toolchain
  holds, the host included.
- `zigbuild.available` is true when both tools answer and, in a Barge slot,
  the tool caches are writable. Otherwise an absent tool is `null`, and
  `missing` holds `{"tool", "reason", "fix"}` entries, with `tool` being
  `zig`, `cargo-zigbuild` or `cache`. `fix` is advice for a person.
- `zigbuild.targets` lists the targets ready for `--glibc`: installed
  `*-linux-gnu` targets with no linker variable set, and empty when unavailable.
  A listed target says nothing about whether the workspace's C dependencies
  will cross-compile.
- Exit 0 means a report was produced, ready or not. A toolchain that cannot be
  queried, for example one that is not installed, exits 1 with no JSON.

## Platform runs

`build`, `check`, `clippy`, `test` and `nextest run` can run on another
platform or machine. `--platform <constraint>` asks for it. With no flag, behaviour is
unchanged. Barge resolves the placement
and executes a remote run; Oxide builds the request and maps the result
([`platform/`](../../../src/bin/oxide/platform/mod.rs)).

- Barge parses `<platform>[+<need>]...` through `PlatformRequirement::parse`
  (see [Barge's platform strings](https://github.com/inflatable-cookie/barge/blob/7bbecb6755b56396beb92ef1415b4869f0ecf3ac/docs/knowledge/runs.md#platform-strings)
  for the need suffixes and units). The base `<platform>` takes `os-arch`,
  `os-any`, `any-arch` and `any`; bare `linux`, `darwin` or `macos` means that
  OS on any architecture, `arm64`/`aarch64` means `any-arm64`, `amd64`/`x86_64`
  means `any-x86_64`, `darwin` and `macos` are aliases, and `host`, `host-host`,
  `host-any` and `any-host` fill in the host's values at parse time. Plain
  `local` (with no `+need` suffixes) runs here as if no platform were set,
  without a Barge lease; `local` with needs passes those needs to Barge for
  host validation. Parsed needs travel in `RunRequest.needs`. `+remote`
  (`any+display+remote`) excludes this host and its local fallback, as
  `remote_only` does; a run with it never falls back here.
  Native runs satisfy a `gpu` need only when the host declares `gpu: true` in
  Barge's `run-targets.json` (with `vram_gib` for a VRAM need). Declare it only
  once every installed Oxide and Effigy includes this pin: an older client
  disables the host display on an unknown `host` key.
- Target and machine registries are forward-compatible with newer Barge schemas
  (see [Barge's targets](https://github.com/inflatable-cookie/barge/blob/7bbecb6755b56396beb92ef1415b4869f0ecf3ac/docs/knowledge/runs.md#targets)
  and [consumption contract](https://github.com/inflatable-cookie/barge/blob/7bbecb6755b56396beb92ef1415b4869f0ecf3ac/docs/knowledge/contracts/consumption.md)):
  `run-targets.json` ignores unknown top-level keys and skips target entries
  that carry unknown fields, and `machines.json` ignores unknown fields and
  keeps them when rewritten.
- Barge authenticates daemon replies, so a remote run requires a paired daemon
  that signs `/v1/state` and every reply. An unsigned or badly signed daemon is
  refused at the connecting stage, and Oxide reports the machine and the reason
  (`remote runs require a paired daemon with signed responses`).
- Other commands need their output here: they refuse the flags, and a leased
  one ignores the variables with a note, except that `local` needs no note.
  An external subcommand keeps a `--platform` whose value is not a platform
  requirement.
  `oxide exec` accepts `--platform` before its `--` separator. Only direct
  `cargo check`, `cargo clippy`, `cargo test` and `cargo nextest run` can go
  remote. Use bare `cargo` with an optional `+toolchain`, or the Cargo
  binary of an installed rustup distribution. The machine resolves the
  distribution for its own host triple. Cargo options before the subcommand,
  other Cargo commands and other tools keep running here with a note.
  A host placement launches the original tool with ordinary `exec` custody.
- The request's owner is the Git work-tree root. Local fallback is allowed.
  Its run budget is the execution budget, or seven days without one.
- For an independent run without display or remote-only needs, a qualifying
  remote slot wins the poll. When none qualifies, a matching host can reserve
  an Oxide build permit in the usual queue. Oxide waits for both until either
  qualifies and uses that same reservation for local slot admission. Joined runs
  use their outer session's permit route. Display runs take Barge's display
  order without reserving a local permit ahead of time: a free remote display
  target comes first (a sleeping one is woken), and the unlocked host display
  takes the run only when no remote display target qualifies. A full remote
  display target is waited for within the capacity wait before the host is used.
  [Barge's placement order and live-state filters](https://github.com/inflatable-cookie/barge/blob/7bbecb6755b56396beb92ef1415b4869f0ecf3ac/docs/knowledge/runs.md#resolution-order)
- Oxide shows wait positions for the host or machine and prints Barge's
  explanation once as `oxide: placement: …`, including any skipped-target notes
  (such as a `run-targets.json` entry skipped for an unknown field). Ctrl-C
  cancels the wait. A matching host remains Barge's fallback when its capacity
  wait ends. The wait is unbounded without an admission budget, whose expiry
  ends admission with exit 124.

| Placement | What Oxide does |
| --- | --- |
| This host | Takes a local slot, using the reservation when supplied. |
| This host (display) | Holds Barge's host display lease through the local command, takes a local slot, and returns the display lease once the command stops. |
| A machine | Runs there. No local slot is leased and no host build permit is taken. |
| A local container | Returns the lease and refuses; not supported yet. |
| Denied | Refuses with Barge's reason. |

### Source

The base is HEAD. The expected tree adds tracked changes and untracked,
non-ignored files, written through a private copy of the index: the caller's
index is untouched, though `git add` writes loose objects. A dirty tree sends
a binary patch. A full checkout bundles the missing history. A shallow checkout
sends a boundary bundle when the machine mirror has its boundary commits. If the
machine has not seen that shallow checkout, Barge seeds its mirror from a
compressed Git pack (up to its 512 MiB seed cap), leaving the slot with a real
shallow `.git`; later runs send a boundary bundle. A gzip archive without
`.git` remains the fallback for older daemons or oversized seeds that fit the
upload limit. On the archive path, build scripts that invoke Git fail, and
Barge puts a diagnostic at the top of the run log. `.gitattributes` rules that
change archive contents can also make tree verification fail.
Submodules are not uploaded. Oxide sends `submodules = checkout` when the tree
records any, and Barge checks each gitlink out on the machine at the commit the
tree records, from the tree's `.gitmodules`, through the credential relay, to
depth 4 with a size cap, and the gitlink's path must be named in the tree's
`.gitmodules`. Oxide asks only when every submodule is initialised, clean and at
its recorded commit, recursively. Otherwise the refusal stands before placement
and names the submodule: `submodule vendor has uncommitted changes`,
`submodule vendor is not initialised`, `submodule vendor is not at its recorded
commit` or `submodule vendor is not in .gitmodules`. The caller's gitlinks are
checked before `git add`, which would otherwise record a submodule's current HEAD
and hide the mismatch. An embedded repository that `add` newly records is checked
after it, under the same rules, so an untracked one is refused unless it is
clean and named in `.gitmodules`. Awake machines without
the `submodules` capability are skipped. A checkout that fails at Preparing falls
back to a matching host like any prestart failure.

Git LFS cannot travel in the source upload. When the host satisfies the
requested platform and capability needs, Barge verifies a local fallback;
otherwise the refusal stands before remote placement. A `+remote` run never
falls back to the host.

Pre-send refusals for unsupported source, paths, arguments, checkout
directories and Barge `cwd` validation use `oxide: refused --platform <spec>:
<reason>; <what to do>`.

### The remote command

Remote runs are Barge version 2. `RunRequest.cwd` carries the caller's
checkout-relative directory; the checkout root is sent as no value. Barge
validates the directory and starts both the `prepare` phase and the command
there. Placement skips awake daemons that do not advertise the `cwd`
capability.

- The command phase (`RunRequest.command`) invokes `oxide` directly on the
  remote machine inside [Barge in-slot mode](#barge-in-slot-execution)
  (`BARGE_WORK_DIR`, `BARGE_CACHE_DIR`, `BARGE_SHARED_CACHE_DIR`):
  - Modelled commands (`check`, `clippy`, `test`) invoke
    `oxide <subcommand> --profile <quick|debug|release> [--no-dep-debug] ...`
    with rewritten Cargo options and any trailing `--` arguments.
  - External `nextest run` invokes `oxide nextest run ... [--no-dep-debug]`
    with rewritten options and any trailing `--` arguments.
  - Builds use Oxide's in-slot build entry point with the rewritten Cargo
    options and declared files. Both sides need an Oxide version that supports
    remote builds.
  - Remote `exec` invokes
    `oxide exec --profile <quick|debug|release> [--manifest-path <path>] -- cargo [+toolchain] ...`
    with the wrapped Cargo options checked and rewritten. Put any Cargo
    manifest selection for `cargo fetch` after `--` in the wrapped command.
  - Host-only flags (`--platform`, `--run-result`, `--admission-budget`,
    `--execution-budget`, `--budget-events`) are stripped from the remote argv;
    `RunRequest.budget` bounds the remote run.
  - Remote in-slot `oxide` owns `CARGO_TARGET_DIR`, `CARGO_HOME`,
    `CARGO_BUILD_BUILD_DIR`, the `CARGO_PROFILE_DEV_*` recipe and
    `RUSTC_WRAPPER`/Kache policy, so the host does not inject `--config` profile
    recipes or `RUSTC_WRAPPER=""` on the remote command.
- Barge applies `RunRequest.cwd` directly to both phases. The verification
  `prepare` phase uses a shell launcher and build preparation uses the
  in-slot Oxide entry point. Both set Barge's places as
  Cargo's variables (`CARGO_TARGET_DIR=$BARGE_CACHE_DIR/target`,
  `CARGO_HOME=$BARGE_SHARED_CACHE_DIR/cargo` and
  `CARGO_NET_GIT_FETCH_WITH_CLI=true`), so Barge's Git URL rewrite and
  credential relay apply without literal expansion in `RunRequest.env`.
- The prepare argv is `cargo fetch`, with the command's toolchain selector,
  manifest and `--config` values, so a patch or source replacement applies.
  `net.offline` is left out, because prepare has network access. It adds
  `--locked` exactly when the `Cargo.lock` beside the workspace root is in the
  uploaded tree. Oxide finds that root from the manifests in the upload, applying
  Cargo's selection rule: an explicit `package.workspace`; a package that is its
  own workspace; otherwise the nearest ancestor `[workspace]` that takes the
  package as a member. A member is a package its `members` globs list, or a path
  dependency of a member, in any dependency section (including
  `[workspace.dependencies]` inheritance), that sits under the workspace
  directory, followed transitively. `exclude` removes a package from membership,
  and Cargo does not follow a path dependency that leaves the workspace
  directory. Globs match whole path components (`*`, `?`, `[...]`, `**`). A
  pattern that uses other syntax, such as braces or escapes, matches only its
  literal text, so a package it was meant to list is refused unless another rule
  places it. An ignored manifest neither joins nor blocks a workspace. Only
  automatic default-binary inference for a build runs local Cargo metadata.
  Explicit selections can use a toolchain installed only on the machine. A package
  the upload's manifests place in no workspace is refused before the run, as the
  command would refuse it.
  The machine's rustup and Cargo tools come from operator-mounted, read-only
  directories, with `PATH` and `RUSTUP_HOME` set by the machine. A requested
  toolchain must already be installed there. If it is missing, the run fails at
  `Preparing` and follows the matching-host fallback.
- A run from outside the checkout refuses. Both phases start in the caller's
  directory, so nested `.cargo/config*` and `rust-toolchain*` files apply.
  Lockfile selection uses the nearest manifest in the uploaded tree.
- A nested setting that is present locally but absent from the uploaded tree
  refuses before the command is sent. When the host satisfies the platform and
  capability needs, Barge verifies a local fallback; otherwise the refusal
  stands.
- Path options are rewritten relative to the caller’s directory, and refuse a path outside
  the checkout: `--manifest-path` (and `-m`), a `--target` or
  `CARGO_BUILD_TARGET` specification file, `--lockfile-path`, `--artifact-dir`,
  `--out-dir`, and nextest's `--archive-file`, `--binaries-metadata`,
  `--build-dir-remap`, `--cargo-metadata`, `--config-file`, `--extract-to`,
  `--target-dir-remap`, `--user-config-file` (`none` stays) and
  `--workspace-remap`.
- A relative path in `--config` starts at the working directory.
- Only these caller variables are sent: `CARGO_BUILD_TARGET`,
  `CARGO_ENCODED_RUSTFLAGS`, `CARGO_INCREMENTAL`, `CARGO_PROFILE_*` (except
  those the recipe sets), `CARGO_TERM_COLOR`, `NEXTEST_PROFILE`,
  `RUSTDOCFLAGS`, `RUSTFLAGS`, `RUSTUP_TOOLCHAIN`, `RUST_BACKTRACE`,
  `RUST_LIB_BACKTRACE` and `RUST_TEST_THREADS`. Remote in-slot `oxide` owns
  the [wrapper policy](#inherited-rustc-wrapper), so `RUSTC_WRAPPER=""` is not
  injected into `RunRequest.env`. This also applies to `exec`. Wrapper
  variables such as `CARGO_TARGET_DIR` stay on the caller, so a wrapper
  expecting files there needs a local run.
- Any other argument or sent value naming a local path refuses: an absolute
  path anywhere (including after `-L` or `=`), `~/`, a `file:` URL, or a
  relative path that climbs out with `..`. Other URLs pass, as do nextest
  filtersets, where `/…/` is a regex. A path on the machine therefore cannot be
  named either.
- Toolchain. A checkout with `rust-toolchain.toml` or `rust-toolchain` at its
  caller’s directory or an ancestor up to the root uses that pin. A caller that
  sets `RUSTUP_TOOLCHAIN` sends it as it is. Otherwise
  the machine gets `RUSTUP_TOOLCHAIN` set to the local release, such as `1.100.0`,
  without a host triple, so both machines compile with the same Rust. Only an
  official toolchain has a release to send: `RUSTC` must be unset, the `rustc`
  that PATH resolves must be rustup's proxy, and rustup must name the active
  toolchain `<release>-<host triple>` (or `stable-<host triple>`). A linked or
  custom toolchain, a compiler found ahead of rustup on PATH, even one that
  reports a plain release, a nightly or beta, or an unreadable compiler sends
  nothing. Oxide prints one `oxide:` note, and the machine's default or the
  local fallback applies.
- The `--run-result` record of a remote run carries Barge's result plus
  `requested_toolchain` (the `RUSTUP_TOOLCHAIN` the request sent, or null when
  the checkout or the machine chose it) and `requested_platform` (the requested
  platform string, including any `+need` suffixes). Barge's `toolchain` is the
  compiler the machine reported, and `platform` is its concrete `os-arch`.
  Version 2 runs no probe, so it is null. The default summary names the
  requested platform when it differs from the machine's concrete platform;
  `OXIDE_VERBOSE=1` also prints the requested toolchain and Barge's optional
  `image` (which identifies the operator-configured image used for the run and
  is preserved in `RunResult.image`).
- The caller's Cargo configuration files and rustup directory overrides do not
  travel. `clippy --fix` and nextest `--rerun` refuse.

Both phases run in the machine's operator-configured Podman image when it has
one. Barge's version 2 places are `BARGE_WORK_DIR`, `BARGE_SCRATCH_DIR`,
`BARGE_CACHE_DIR` (kept per repository and slot) and `BARGE_SHARED_CACHE_DIR`
(kept across repositories on the machine). The prepare phase runs at
`Preparing`, after `Syncing` and before `Running`, with network access. The
command then runs at `Running` without forcing Cargo offline; build scripts
may use the network as they do in local runs. Credentials are available only
during prepare, through Barge's Git credential relay and secrets. Oxide does
not set `command_offline`, so the shared environment is unchanged.

A prepare failure has `failed_stage: "preparing"` and happens before the
command starts. It follows the same matching-host fallback as `Fetching` and
`Toolchain`: Oxide re-resolves locally through Barge to verify both the
platform and every requested capability need (acquiring a host display lease
when needed). A qualifying host runs the command locally, and any other host
exits 75 with the stage and reason. Barge reports a prepare that exits
non-zero with that phase's own exit status, so Oxide reads `failed_stage`
rather than treating the exit status as the command's. The build readiness
refusal is an ordinary Oxide error.
Output from prepare does not count as the command having started, so an
admission window that closes during prepare still ends the wait.

Private Git dependencies fetch during `prepare` through Barge's Git credential
relay, using the initiating Mac's Git credentials. Barge seals each answer to
the run, and the remote machine does not keep it. The client must stay connected
through `prepare` to answer relay requests. A denied or unavailable credential
fails preparation and follows the matching-host fallback or exits 75 as above.

See Barge's [version 2 places and phases](https://github.com/inflatable-cookie/barge/blob/7bbecb6755b56396beb92ef1415b4869f0ecf3ac/docs/knowledge/runs.md#version-2-places-and-phases),
its [remote execution contract](https://github.com/inflatable-cookie/barge/blob/7bbecb6755b56396beb92ef1415b4869f0ecf3ac/docs/knowledge/runs.md#remote-execution)
and the [migration example](https://github.com/inflatable-cookie/barge/blob/7bbecb6755b56396beb92ef1415b4869f0ecf3ac/docs/knowledge/contracts/consumption.md#migrating-remote-runs-to-v2).

Output streams live to stdout and stderr. Barge sends a keepalive after 15
seconds of quiet; the client enforces a 60-second idle timeout for daemons that
advertise keepalives. On timeout it tries cancellation when requested, then a
short result fetch. If neither confirms the outcome, Oxide returns 76 with the
unconfirmed-result guidance and never repeats the command. If a confirmed
result's log holds more than arrived live, the whole log follows on stderr.
Ctrl-C or a termination signal cancels. Oxide returns the machine lease on
normal completion, errors and unwinding. SIGKILL cannot run cleanup; Barge
reclaims leases whose holders have ended at placement. An operator can free a
stuck reservation explicitly with `barge run return <id>`.

### Outcomes

| Barge outcome | Oxide exit |
| --- | --- |
| `Exited { code }` | that code |
| `Signalled { n }` | 128 + n |
| `Cancelled` | 130 |
| `BudgetExpired` | 125 (execution budget) |
| Capacity wait or preparation outlasting admission | 124 (admission budget) |
| Build readiness refusal or artifact return failure | 1 |
| `Infrastructure`, host matches platform and needs | runs here instead (holding a host display lease when needed) |
| `Infrastructure` otherwise | 75, with the stage and reason |
| Unconfirmed after start | 76 |

A command that exited non-zero is never run again. After exit 76, check
`barge run status`; Oxide never repeats the command. The admission budget runs
until the machine reports the command running. `--budget-events` records for a
remote run are written when it ends.

In a [nested session](session-broker.md) the outer deadline is absolute. The
machine's run budget is the shorter of the command's own execution budget and
what is left at dispatch, and Oxide cancels at the deadline: exit 124 before
the command starts, 125 after. The outer session ending also cancels, and the
command fails without a result or a local fallback.

The default summary is one short line in the same layout as local runs:
`oxide: <profile> · remote <platform>[ (<requested>)] on <machine> slot <slot> · <outcome> · <elapsed>[ · wake <dur>][ · waited <dur>]`.
The requested platform appears in parentheses when it differs from the machine's
concrete `os-arch`, and the wake time and any capacity wait appear only when
there were some. `OXIDE_VERBOSE=1` adds the `detail` and `log` lines (`strategy`,
`cwd`, `tree`, `toolchain`, `image`, `log`). A platform-placed local run also
records `platform <requested>` in the local summary and `requested_platform` in
`--run-result`.

### Returning build artifacts

- Each `--bin` or `--example` names a file under the workspace's target
  profile. Quick and debug use `debug`, release uses `release`, and an
  explicit target adds its triple before the profile. Without a selector,
  Oxide asks local Cargo metadata for the single binary or `default-run`, as
  for `oxide run`. Ambiguous selections refuse before a remote lease. If
  Barge's preview selects this host, the original build can still run locally.
  If Cargo config can choose a target, pass `--target` or name the files
  directly. Oxide checks the synced config layers and checks again in the
  machine's Cargo environment before Cargo runs.
  [Cargo configuration](https://doc.rust-lang.org/cargo/reference/config.html#buildtarget)
- A repeatable `--artifact <path>` gives the complete file set, including for
  target layouts that need an explicit filename. Paths name final regular
  files relative to the workspace. Git must ignore generated files outside
  `target/`. Local placements use the original Cargo build options.
- Readiness runs before Cargo runs on the placed machine, as the first step
  of Barge's prepare phase. It uses the synced workspace's toolchain and
  the same [target and glibc checks](#readiness-before-a-lease) as a local
  build. A refusal names the machine and prints the fix, returns Barge's
  lease and exits 1 without a fetch, a build or a fallback.
- On the machine, Cargo puts final target files in a fresh directory inside
  Barge's synced checkout. Its intermediates stay in the slot cache, with
  separate zigbuild recipe identities. Barge collects the requested files and
  their executable flags after the build. Each file is limited to 256 MiB and
  the collection to 768 MiB for up to 32 requested files. See the pinned
  [Barge output contract](https://github.com/inflatable-cookie/barge/blob/5b6e193e551439e735d526a18c760918eb2141a5/docs/knowledge/runs.md#declared-outputs).
- Every requested file must be collected and pass Barge's size and digest
  verification before Oxide publishes any of them. Oxide restores executable
  permissions and atomically renames each verified file into place. Publication
  uses checkout custody and verifies existing owned roots and their links.
  In permanent mode on a profile-layout checkout, an unrecorded `target/<member>/…`
  member (such as `<triple>/<profile>` before any local cross build) whose path
  under `target/` is absent binds and creates its member link into the selected
  owned root under checkout custody (checking Git's ignore prerequisite first,
  matching a local build) and publishes through it; an existing real directory
  there, or an unrecorded member in ephemeral mode, stays local in `target/`.
  A placement that would move an existing recorded member link to another root,
  or whose link does not resolve to its committed root, refuses (`bind it with a
  local Oxide command` or `oxide outputs adopt`). Traversing any unowned
  symlink or non-directory refuses without following it, naming the path and
  remedy.

### Run result

`--run-result <path>`, or `OXIDE_RUN_RESULT`, writes Barge's `RunResult` JSON,
including `source_mode` for a seed, bundle or archive and `image` when the
machine used an operator-configured image.
A remote build includes Barge's `outputs` records and an `artifact_paths`
map from Barge's collection paths to workspace-relative filenames. These
records describe collection on the machine. A return or publication failure
is reported in the caller's diagnostic and exit code.
A local run records machine `local`, its source tree, an empty log and
`image: None`. Only a confirmed outcome is recorded: an earlier record at the
path is removed at the start, and any other file there refuses. It needs a Git
checkout with a commit. Leased children do not inherit the variable.

## Cross-checkout freshness

Cargo 1.97.1 and 1.100.0 fingerprint local units by relative path and file mtime. It treats
an input whose `path_mtime <= reference_mtime` as fresh, and it embeds the
checkout path in some dep-info. Without a gate, a slot reused from another
checkout can keep stale units. The gate runs before Cargo whenever a slot's
recorded content needs to be reconciled with the current checkout:

1. After each leased command whose Cargo ran, the slot records its compile
   origin: the canonical checkout path, the `HEAD` tree, the Git blob digest of
   each dirty or untracked non-ignored file, the state of each declared submodule,
   and a build anchor (the time after Cargo's group is empty).
2. Oxide diffs the two states with Git. Within one checkout, each differing
   file whose mtime is not newer than the anchor gets its mtime set to now, so
   Cargo rebuilds it. The gate never changes file content, Cargo's fingerprints
   or the slot itself.
3. If the checkout path changed, Oxide refreshes only the files Cargo actually
   fingerprints for the slot's compiled local units, never every tracked file in
   the repository. Oxide asks `cargo metadata` for the local packages, in the
   command's own context, with `--offline --locked` added so metadata never
   downloads or writes the lock, and reads the slot's compiled unit
   fingerprints and encoded dep-info under its held lease (both layout v1
   `<profile>/.fingerprint/<pkg>-<16-hex>/` and layout v2
   `<profile>/build/<pkg>/<16-hex>/fingerprint/`):
   - `CheckDepInfo` binary `dep-*` inputs for compiled workspace units, mapping
     package-relative and origin-checkout absolute paths to the current
     checkout;
   - `RerunIfChanged` paths for build scripts that declared them (expanding
     directories and inside-checkout directory symlinks to their Git-listed
     files);
   - whole-package file lists only for packages whose build script recorded
     `Precalculated` (Cargo's default when no `rerun-if-changed` was declared).

   A command can reuse a successful metadata response when another slot
   reaches the probe. Before probing, Oxide observes the workspace manifests
   and path dependencies, lockfile, effective Cargo config, toolchain,
   arguments, environment, and target discovery paths, including ignored
   targets. The config observation covers both filenames, including absent
   candidates, in each ancestor's `.cargo` directory and Cargo home. Before
   reusing the response Oxide checks those inputs again. A changed, unreadable,
   or unsupported input takes the usual Cargo probe path.
   Each slot still gets its own freshness comparison. The response lives
   only in memory for that command.

   Oxide intersects today's candidate set (Git-listed non-foreign files,
   differing paths, origin uncertain paths and changed submodule files) with
   that Cargo input set. Files outside Cargo's input set — such as non-Rust
   trees alongside a root Cargo package — are never touched. New inputs in the
   current checkout still rebuild because any newly referenced source or
   included file changes its referencing input (which is in dep-info), new
   targets have no prior unit in the slot, and `RerunIfChanged` directories or
   `Precalculated` packages expand against the current checkout's Git listing.
   Registry, Git and outside-checkout path dependencies stay warm. That
   includes a registry or Git package the command's features leave inactive: a
   slot built with more features (for example `--all-features`) holds units for
   packages `cargo metadata` does not list, so Oxide also reads the workspace
   `Cargo.lock` and treats every package it records with a source as external.
   A path package carries no source there, so a unit of an inactive path
   dependency, or of a package the lock does not list, still refuses (`slot unit
   for package <name> is outside this checkout's Cargo metadata`). A name that is
   both local and external still refuses as ambiguous, and so does a lock that
   cannot be read or parsed, or is larger than 16 MiB. Any metadata
   failure, oversize output, a local manifest Git cannot see, two packages in
   one directory or sharing a name, or unreadable/corrupt/unmapped/checksum-mode
   slot inputs refuses sharing before touching any file, and the command tries
   another slot or builds cold. Tracked files deleted in the working tree (and
   dangling symlinks) are treated as changed content rather than read failures;
   unreadable entries still refuse.
4. A built-in build command may get a missing `Cargo.lock` generated offline by
   `cargo generate-lockfile`, with its own arguments. A stale lock, an uncertain
   offline answer, or a help request refuses the slot. Cargo's own `--locked` and
   `--frozen` refusals stand, with Cargo's message and exit code.
5. The slot keeps an uncertain set of paths that differed or changed during a run,
   so the next checkout refreshes them too. Past 4,096 paths the slot stops being
   shared.
6. Declared submodules (at most 32, one level deep) are checked in both the index
   and `HEAD`. Two worktree states are recognised: uninitialised, and exact (the
   child's `HEAD` is the declared commit, its tracked files are clean, and its git
   directory lies in this repository's module store). Anything else refuses. The
   gate never runs `git submodule`, never fetches, and never writes a submodule's
   config, index or content.
7. Bounds per snapshot: 64 Git invocations, 60 s of waiting, 16 MiB of stdout and
   200,000 listed files. Each Git call runs with `submodule.recurse=0` and
   `core.fsmonitor=false`. Independent read-only Git queries (`status`,
   `ls-files` and `ls-tree`) may run in parallel under the same cumulative
   budget, and the post-build snapshot reuses the pre-build `HEAD` gitlink
   listing only when `HEAD^{tree}` is unchanged. Any bound refuses the slot
   without a partial fingerprint.
   Deadline accounting cannot prevent host descheduling from delaying the actual return.
8. Cargo's package-cache lock is `<CARGO_HOME>/.package-cache`. Every slot that
   shares a Cargo home waits on the same lock, so trying another such slot after a
   stall cannot help. This rule is the one place a freshness refusal does not move
   on to the next slot. The probe separates the lock wait from its own work: time
   that `cargo metadata` waits on the lock counts towards the command's one lock
   wait and its [limits](#limits-and-progress), with the wait line naming the
   holders. A signal still interrupts it. The 60 s probe allowance starts at the
   first look that finds Cargo clear of the lock, each observed wait pauses it, and
   it never runs past the admission deadline. If a limit ends the wait while
   another process still holds the lock, the command ends with the lock report
   naming the holder and the measured wait, as in [Cargo's package-cache lock](#cargos-package-cache-lock).

Symlinks are covered as follows. A link to a file is digested by its target's
content, and a refresh reaches the target, as Cargo does. A link to a directory
inside the checkout is digested by its target text, since no Git blob holds the
directory. Its files are covered as the Git-listed entries they are. Within one
checkout, a link to a directory that changed refuses, because nothing in that
checkout's listing names what it now reaches. Across checkouts, when Cargo
tracks that symlink (for example through `rerun-if-changed` or a default build
script), the gate expands and refreshes the reached files. A tracked link that
resolves outside the checkout refuses.
A tracked symlink that has become a real directory refuses with
`<path> is tracked as a symlink but is a directory here`. Submodules are unchanged.

An origin is trusted only while the slot's use counter equals the value stamped
when it was written. A command that dies after Cargo starts, a failed post-build
snapshot, a crash between re-stamp and state change, or a slot with no origin
record makes the slot untrusted. The next lease releases and evicts it whole and
builds cold.

If the initial snapshot of a new slot fails or Cargo is unverified, Oxide warns
before running Cargo, gives the reason and recovery steps, and records an affine
build. Unignored generated files under `target` can consume the snapshot budget.
Only the owning checkout can reuse an affine build, and Cargo's timestamps decide
freshness there. A warm affine slot with no notice record also warns on first use.
Oxide remembers the notice for that slot and checkout directory, so it warns
again if it detects the directory was replaced at the same path. To restore the
gate, resolve the reported cause, then run `oxide clean --slots` and build again.

Limits: inputs outside Git or ignored by it are not checked, and files a directory
link reaches are checked only when Git lists them. The summary says so
when another checkout's build was reconciled. Reused workspace units carry the
compiling checkout's absolute paths in debug info. That is tolerable for `quick`,
but wrong for `debug` sessions after that checkout is gone. Local workspace units
do not reuse across checkout paths. The cross-checkout benefit is dependency
reuse.

### Cargo version matrix

The gate, stray detection and dep-info decoder depend on Cargo internals. They run
only on Cargo releases listed in `VERIFIED_CARGO` (`src/bin/oxide/freshness.rs`):
1.95.0, 1.96.1, 1.97.1, 1.98.1, 1.99.1 and 1.100.0, matched by their `cargo -V`
prefix. Oxide itself is pinned to 1.100.0 in `rust-toolchain.toml`.

| Cargo | Default build-dir layout | Stray detection reads |
| --- | --- | --- |
| 1.95.0, 1.96.1, 1.97.1, 1.98.1, 1.99.1 | v1: `<profile>/deps`, `.fingerprint`, `incremental` | `deps/`, `incremental/` |
| 1.100.0 (`3acc79c0c`) | v2: `<profile>/build/<pkg>/<meta>/{out,fingerprint,run}`, `incremental/`, `build/` | `deps/`, `incremental/` and, under a profile that holds v2 units, `build/` |

- Layout is read from the directories Cargo wrote, not from the version alone.
  Cargo 1.100.0's private opt-out (`__CARGO_TEMPORARY_BUILD_DIR_NEW_LAYOUT_OPT_OUT`)
  writes v1 there, and a v1 profile's `build/` keeps its old meaning: build-script
  output, not counted.
- On a cross-checkout reuse, the gate reads the slot's compiled unit
  fingerprint JSON (`CheckDepInfo`, `RerunIfChanged`, `RerunIfEnvChanged`,
  `Precalculated`) and binary encoded `dep-*` files (never writing to the slot)
  to establish Cargo's real input set, and relies on Cargo's
  `path_mtime <= reference_mtime` rule (on 1.100.0 the reference is the v2
  `build/<pkg>/<meta>/fingerprint/dep-*` file). Fixture runs showed a copied
  file with an old mtime stays fresh and a refreshed one rebuilds.
- Cargo 1.100.0 facts rechecked against `3acc79c0c` source and real output: the stale-file
  rule, the encoded dep-info marker `01 00 00 00 ff` with version 1, workspace-relative
  local paths, `cargo metadata --format-version 1`, and the `--locked` refusal wording.
  Its `build.build-dir` setting is stable.

- On any other Cargo, shared reuse is off. A new slot is an affine build reused
  only by its own checkout, and a content slot needing refresh builds cold.
- `cargo -V` and `rustc -vV` run in the command's working directory, so a
  member's `rust-toolchain.toml` counts.
- Not in the slot key, and so unsupported for compiler separation: `build.rustc`
  from config or `--config`, `CARGO_BUILD_RUSTC`, `RUSTC_WORKSPACE_WRAPPER`, a kept
  inherited rustc wrapper, and a `PATH` whose `rustc` belongs to another install
  than its `cargo`.
- A new Cargo release joins the table only after its source facts are rechecked.
- `oxide clean --cargo-cache` (`QUALIFIED_CARGO` in `src/bin/oxide/cargo_home.rs`)
  is qualified on Cargo 1.97.1 (`c980f4866`) and Cargo 1.100.0 (`3acc79c0c`); see
  [Cargo home hygiene](#cargo-home-hygiene).

### Stale-unit pruning (layout v2)

In Cargo layout v2, each compile or build-script unit lives in its own
`<profile>/build/<pkg>/<16-hex>/` directory (`fingerprint/`, `out/`, optional
`run/`). Before releasing a warm slot after a clean build (exit 0, no signal,
watchdog or budget stop, and positive group closure), Oxide prunes stale unused
unit directories while still holding the slot's exclusive Barge hold and before
taking the pool or admission lock for release:

- **Filesystem observation:** before Cargo starts on a warm slot, Oxide checks
  the mount's `noatime` flag and uses a `futimens` + `pread` probe to confirm
  that a read updates `atime` when `atime < mtime`. It arms the regular files
  under a verified unit's `fingerprint/`, `out/` and `run/` by setting
  `atime = mtime - 1 s` where necessary, preserving `mtime` with `UTIME_OMIT`.
  Units that cannot be fully armed stay in place. The freshness gate restores
  access times after reading owned layout-v2 fingerprint and dep-info files
  on the slot filesystem, so switching worktrees does not refresh their use.
- **Keep rule:** any unit whose subtree timestamps show it was written or read
  at or after the build start minus one second stays in place. Units used in
  the last seven days also stay unless superseded. The cold pass only records
  activity and prepares the primary fingerprints for observation.
- **Superseded compile units:** within a profile member and package directory,
  Oxide groups recognized units by Cargo's fingerprint filename, target,
  profile, enabled and declared features, compile kind, compiler, flags and
  config. The path and dependency hashes may differ across worktrees. Cargo
  executable outputs may have plain or unit-hashed names, with a matching
  macOS `.dSYM` bundle. This includes build-script compile executables.
  Oxide keeps the two newest evidenced generations in each group. Units
  observed in use during the same build share a closeout sequence number and
  a build start. The end of the walk under the exclusive hold bounds access
  timestamps attributed to that generation. A candidate's full last
  activity time must precede the start of two later observed generations.
  This also lets older records and units first reached after a bounded walk
  become eligible, even if an earlier read could not be assigned to a build.
  Reads from skipped, failed or partially observed builds extend protection
  without creating new generations. Legacy writes that predate tracking can
  also supply generations by write time if they show no later read. Every
  unit used in the current build stays. Ambiguous output shapes and
  build-script run units are ineligible for superseded pruning.
- **Conservative shape & boundary checks:** layout v1 members (those holding
  `deps/` or `.fingerprint/`), units missing `fingerprint/` or holding entries
  outside `{fingerprint, out, run}`, symlinks, foreign-owned entries and
  cross-mount entries stay untouched. Oxide checks the whole subtree and its
  timestamps before unlinking a unit bottom-up via directory descriptors.
  It removes the package directory only if empty. Profile-level incremental
  data is outside the unit walk.
- **Bounds and continuation:** the arming deadline is 200 ms and the
  closeout deadline is 500 ms, clamped to command budget. Walks are capped
  at 16 profile members, 4,096 packages per member, 16,384 units,
  50,000 entries and depth 32. Closeout deletes at most 256 units.
  A bounded release records its position in sorted profile, package and unit
  order and the next warm release resumes there before wrapping to the
  beginning. A directory exceeding its listing cap is skipped. Partial scans
  can trim against two newer known generations whose identities still match.
- **Activity:** the version 4 record
  `<pool>/oxide-managed/units/<slot_id>.json` is bound to the current store,
  slot and incarnation. It records when tracking began before the first
  build it tracks. Before resetting access times, Oxide persists newer
  pre-arm observations so failed or interrupted builds preserve earlier
  reads. Check-only commands (`check` and `clippy`) can skip the walks for
  one hour after an uninterrupted full scan with a matching
  `<slot_id>.complete` stamp, while all recorded units are younger than seven
  days. Versions 1 through 3 still supply age observations. A complete
  version 4 scan rebuilds the retention index and enables the check shortcut.
- **Unit-record cleanup.** Slot IDs are allocated in order from the ledger's
  `next_slot` and are never reused, so `units/<slot_id>.json` and
  `units/<slot_id>.complete` belong to one slot for ever. Oxide removes both
  where it retires a slot and knows the ID (`oxide clean --slots`, a
  project-cap replacement, discarding an untrusted slot, recovering a lost
  slot). Slots the pool's own capacity eviction removed, and records older
  versions left, are swept after each leased command's prune closeout: Oxide
  reads the ledger without the pool lock, then probes slot IDs in order and
  deletes the regular `<id>.json` and `<id>.complete` files of each ID that is
  below `next_slot` and that no ledger row holds. A record's name is fixed by
  its slot ID, so the sweep never lists the directory and never touches any
  other name (temporary files, symlinks, unfamiliar names). A slot created
  after the ledger read has an ID at or above `next_slot`, so its records are
  never taken. An unreadable ledger or a row that is not a numeric ID deletes
  nothing. One sweep probes at most 1,024 IDs, deletes at most 256 files and
  takes at most 100 ms (clamped to the remaining command budget), but always
  probes at least one ID. It saves the next ID to probe in
  `units/.sweep-cursor` and resumes there, so a large directory empties over
  several commands without replaying anything; passing the last allocated ID
  clears the cursor. The cursor is only a hint: a missing or unreadable one
  starts from ID 1.
  `oxide status` never deletes them.

### Kache incremental graph ownership

Kache 2.5.0 keeps private rustc graphs under
`<profile>/incremental.kache-auto/v2/<unit-key>/rustc/`. A compiler lease
takes a nonblocking exclusive `File::try_lock` on the unit's `unit.lock` and
keeps it through compiler completion and state publication. Kache's graph
cleanup retains the directory and lock inode so a process that already opened
the file cannot lock a different inode from a later compiler. A completed
compile replaces or removes `state.json`, updating the unit directory mtime.
Kache's own age check uses the later of that mtime and `last_used_secs` in
schema 1 `state.json`. An immediate lease can leave a graph without a state
file. [Kache incremental policy and cleanup](https://github.com/kunobi-ninja/kache/tree/5a78a0c58fe395f2baed1a1aab9601f745b1bd1c/src/incremental_policy).

Kache can also import a graph from another worktree. It opens the donor's
existing `unit.lock` and takes the same nonblocking exclusive lock before it
reads the seed marker or graph. It holds the lock through the copy or
copy-on-write clone and publication of the receiver's private copy. The import
does not update the donor's age record. This is distinct from seeding Cargo
target files, which Oxide disables with `KACHE_SEED_NEW_TARGETS=0`.
[Kache worktree seed importer](https://github.com/kunobi-ninja/kache/blob/5a78a0c58fe395f2baed1a1aab9601f745b1bd1c/src/incremental_policy/worktree_seed.rs#L360-L449).
The regression test keeps a donor graph during a concurrent import, then starts
a fresh bounded sweep for post-build trimming before checking that an edit
rebuilds the graph.

Oxide trims recognized graphs after a clean, closed Cargo build in a reused
slot whose exclusive Barge hold it still owns. It checks the managed wrapper's
release before Cargo and trims only the layout above on a verified local
filesystem that enforces ownership. Direct Barge in-slot execution has
path variables and leaves graph ownership with its outer runner. Oxide's Kache
target maintenance settings stay disabled.

The idle window is four hours. A Farmyard slot sampled on 2026-12-22 held 838
graphs, of which only 17 had been written within that window. A candidate's
unit mtime and recorded last use must both precede the idle cutoff and the
current build. Oxide checks them under the existing `unit.lock`. A busy lock
keeps the graph, including while another slot imports it. Unknown unit layouts,
in-flight or unrecognized state, symlinks, foreign owners and other-device entries
are retained.

Oxide removes the seed marker and detaches the verified graph under the lock,
then waits within the closeout budget for the rename to sync before unlinking
its contents. It leaves the unit directory, lock inode and policy state in
place. A later bounded pass can finish removing a detached graph after an
interrupted unlink. Kache gets up to
150 ms, 12,500 inspected entries and 64 graph removal attempts from the Cargo
closeout's existing time, entry and deletion budgets. Filesystem calls reach
their normal completion before the next deadline check. The slot keeps a
cursor in sorted profile and unit order and wraps after the last profile.

## Crash recovery

Oxide manages crash recovery for its own commands. Other lease users keep their
explicit recovery.

- While a command holds a lease, it holds an exclusive `flock` on its control
  record's lock file. The kernel drops that lock when the process dies. The record
  names the holder (PID, process start time and holder string), the lease ID, the
  phase and Cargo's process-group ID.
- Pool-lock and admission-class waits are normally bounded by the admission
  window or a 120 s backstop. Slot return uses the priority path described
  under [time budgets](#time-budgets). It still takes the admission writer
  lock before publishing the release.
- Ctrl-C and termination signals (INT, TERM, HUP, QUIT) are forwarded to the
  group, and the group is continued after them so a stopped member acts on the
  signal. Oxide releases only after the group is empty. If the finished child's
  [slot return times out on the pool lock](local-lease.md#commands), Oxide keeps
  the child's status and leaves the slot for automatic recovery.
- A group that does not own the terminal's foreground reads `/dev/null` instead
  of a terminal standard input, so a background read cannot stop the job. A
  program Oxide runs in the foreground owns it, and a job-control stop (Ctrl-Z)
  hands the terminal back, stops Oxide with the job, and on resume gives the
  terminal and SIGCONT back to the group.
- A signal received while Cargo runs ends the command with 128 plus the signal:
  a `run` never launches its program after it.
- A later command recovers a dead lease automatically only when all of these hold:
  the record lock is free; the lease is the record's own; and either Cargo never
  started or `killpg(pgid, 0)` returns `ESRCH`. On macOS, `EPERM` means a group
  of only unreaped zombies, so the slot stays held. No PID age, TTL or start-time
  comparison is used.
- A surviving group member, a reused group ID or any other error keeps the slot
  held. A follower takes another compatible slot or waits. It never touches the
  held one.
- If Cargo had started, the recovered slot has no trusted origin. The next lease
  evicts it and builds cold.
- A command that dies after "Cargo starting" but before recording its group cannot
  prove the group empty. The slot stays held and `oxide status` marks it
  interrupted. `oxide pool recover-interrupted <slot>` releases it explicitly. The
  command refuses while a live command holds the record.
- Each automatic recovery is logged in the control state. `oxide status` shows the
  newest 16.
- Accepted residual risk: a descendant that leaves the group with `setsid` is
  invisible to `killpg`. If it still writes in the slot, the slot can be reused
  under it.

## Inherited rustc wrapper

**Rustc wrapper.** For local leased commands, Oxide uses Kache found on `PATH` when `[compiler_cache] mode` (or `OXIDE_COMPILER_CACHE`) is `auto` and private setup succeeds. It creates a private same-volume store and a private local-only config, runtime, daemon temporary directory (`tmp/`) and socket. The runtime directory, config and socket live under one machine-wide short root — `/private/tmp` on macOS, `/tmp` elsewhere — in an owner-only `ok-<uid>-<store-hash>` directory keyed by the store, a Barge run's fixed size cap, the runtime layout version (`runtime-v4`) and the effective uid, never by `TMPDIR`, the checkout or the working directory. Every local build on the host that uses one store therefore reaches one runtime and one `kache-engine daemon`, so the daemon count stays bounded however many scratch or temporary directories run builds, and no daemon writes into per-run scratch. Because the runtime layout version changed for `runtime-v4`, upgrading moves new builds to a fresh runtime and daemon while reusing the existing store and leaving any pre-upgrade daemon untouched until its idle timeout expires — including a daemon that inherited a deleted per-command temporary directory (oxide#531), a per-task working directory (oxide#532) or the caller's whole environment (oxide#536). A runtime directory or `tmp/` subdirectory with a foreign owner, a mode other than `0700`, or a non-directory entry is refused like the other private state. macOS's periodic `/tmp` cleaner can remove the runtime's `.oxide-kache-v1` marker, `tmp/`, config and socket after about three days untouched while the owner-only directory survives; setup then marks that verified directory again under the setup lock, recreates `tmp/` with mode `0700`, and rewrites the config and shim as usual. Both daemon start paths — the `kache daemon start` Oxide runs before launching Cargo (or a Barge in-slot command), bounded to 15 seconds total and interrupted by signals or admission-deadline expiry, and the one inside the private shim (`shim-v7`) before every compiler invocation — start from an empty environment with the same explicit allowlist: `PATH`, `HOME`, `USER`, `LOGNAME`, `SHELL`, `LANG`, `LC_ALL`, `LC_CTYPE`, `LC_MESSAGES`, `SDKROOT`, `DEVELOPER_DIR`, `CARGO_HOME`, `RUSTUP_HOME`, `XDG_CONFIG_HOME` and `XDG_CACHE_HOME` when set, plus `TMPDIR`, `TMP` and `TEMP` pointing at `<runtime>/tmp`, `KACHE_CONFIG`, `KACHE_HOST_CONFIG=""`, `KACHE_CACHE_DIR`, `KACHE_RUNTIME_DIR`, `KACHE_SOCKET_PATH`, the seven maintenance/seeding switches at `0` and `KACHE_MAX_SIZE` when a Barge run caps it. `KACHE_LOCAL_ONLY` is omitted because `local_only = true` is already in `kache.toml` and passing it triggers a remote-in-env warning. The switches are `0` on both paths because they match the private config and keep target-directory maintenance and seeding disabled. Oxide's two explicit start paths therefore keep caller markers, project secrets and foreign `KACHE_*` values out of the shared daemon, while compilers, build scripts and tests keep the caller's full environment and working directory. The Barge in-slot path gives the daemon the shared `CARGO_HOME` the Cargo child sees. The daemon also starts in the runtime directory, so it starts off per-command temporary directories and checkouts: it outlives the first command, whose checkout may be deleted (trashed) or sit on a removable volume while the daemon lives on (oxide#532). Kache 2.5.0 computes keys from the client invocation's environment snapshot and reads its private config explicitly, so the allowlist keeps cache keys and restores unchanged; the daemon's own startup environment only supplies its config, tool/log paths and runtime temp directory. For the pre-Cargo (and Barge in-slot) `kache daemon start`, Oxide captures a bounded 4 KiB tail of stderr and stdout (preferring stderr, falling back to stdout) and stops any helper left in that failed attempt's process group. After a normal non-zero exit it retries once within the same 15-second total limit (after a brief 50 ms pause when time remains); timeouts, children killed by a signal, Oxide signals and admission-deadline expiry are not retried. If the retry succeeds, Kache stays active with no warning and the `OXIDE_VERBOSE=1` `cache:` detail line records the first exit summary. If the start still fails, Oxide disables Kache for that command, prints the warning including the last non-empty line (escaped and bounded to 160 characters plus `…`, without printing secrets or the environment), and sets `RUSTC_WRAPPER=""` rather than letting the compiler invocation auto-start a daemon with a per-command temporary directory. The shim also recreates `<runtime>/tmp` (`mkdir -m 700`) and runs the env-cleared `kache daemon start` in a subshell `cd`ed to the runtime directory before every compiler invocation — covering both idle exit (missing socket) and crash/`SIGKILL` (stale socket), without changing the caller's working directory, `TMPDIR`, `TMP`, `TEMP` or `KACHE_LOCAL_ONLY=1` for the compiler invocation. A healthy daemon responds in roughly 7 ms. While a changed size limit is being applied the shim also holds each invocation until the daemon is replaced, for at most 10 minutes, and after that runs it uncached (see [Compiler cache size limit](#compiler-cache-size-limit)). Known remaining gaps: the shim's `daemon start` call has no portable shell timeout, its `|| true` avoids breaking builds if the helper exits non-zero, the runtime key does not include the Kache binary (an in-place Kache upgrade's internal daemon-replacement path is unverified), and a daemon that Kache itself auto-starts — after a failed shim start or if the daemon dies between the shim's start and a compiler invocation connecting — inherits that compiler invocation's full environment (including caller markers and secrets) and working directory; the shim's pre-invocation start makes that window a narrow race rather than the normal cold-start path. A present but wrong marker, a wrong mode or owner, and a store without its marker still refuse. A disabled compiler cache for any reason other than configuration, environment or a missing Kache is named once in the post-build summary. The daemon also exits after 30 minutes idle (`[cache] daemon_idle_timeout_secs`, [Kache's idle shutdown](https://github.com/kunobi-ninja/kache/blob/main/docs/daemon/lifecycle.mdx#idle-shutdown)); the next build restarts it. A private wrapper restores those settings after Cargo applies its environment configuration and disables target-directory maintenance. Ambient Kache settings or a host config cause a fail-closed bypass, as does unverified private state. Nested Oxide commands recognize the complete, verified Oxide-managed environment; foreign settings still bypass Kache. Concurrent first setup publishes complete private files and serializes directory ownership marking. Status reports the decision. [Barge in-slot commands](#barge-in-slot-execution) use their shared cache directory and, on Linux, a runtime per run.

Otherwise Oxide sets `RUSTC_WRAPPER=""`, bypassing inherited wrappers such as sccache. The override beats Cargo config and child Cargo calls inherit it. Plain Cargo is untouched. `RUSTC_WORKSPACE_WRAPPER` and the clippy driver are untouched. `OXIDE_ALLOW_RUSTC_WRAPPER=1` keeps the inherited wrapper instead; interruption and toolchain identity for that path remain unqualified.

When the Kache daemon drops a compiler execution response (its client reports `incomplete compiler execution response` and the unit fails), the build fails the way the two exit-101 cases in oxide#494 did: a retry with no change usually passes. Oxide does not retry automatically. When a leased child exits non-zero and its compiler output carried that message, Oxide prints one line after the post-build summary saying the compiler cache daemon dropped a response, that retrying usually passes, and that `OXIDE_COMPILER_CACHE=off` bypasses Kache for one run.

### Compiler cache size limit

`[compiler_cache] max_size` in the user config sets the size limit of the local
Kache store. It is a config-file setting only; there is no environment variable.

- **Value.** Whole bytes, or a whole number of decimal or binary units, from
  5 GiB (Kache's own default floor) to 16 TiB. Zero, a value Oxide cannot parse
  and a value outside the range refuse every command that reads the config,
  naming the file and `[compiler_cache] max_size`. Oxide checks nothing about
  the volume.
- **Unset.** Oxide passes no size, so Kache applies its default (5% of the
  volume holding the store, between 5 GiB and 100 GiB). Status says so.
- **Set.** Oxide writes `[cache] local_max_size` in the private config, as
  `<n>GiB` for whole GiB and exact bytes otherwise, so equal sizes have one
  spelling. That file is the only place the size lives: Oxide exports no
  `KACHE_MAX_SIZE` for it to the Cargo child, the shim or either
  `kache daemon start`, and the size is not part of the runtime key. A variable
  on a daemon's command line would win over the file for that daemon's whole
  life and stop it following a change. The store, runtime, shim and socket are
  the ones the store has always had, and the existing store is reused.
- **Barge in-slot runs** keep their fixed `12GiB` limit over their own store,
  pinned as `KACHE_MAX_SIZE` and keyed into their runtime, and never read this
  setting.
- **Ambient settings.** An inherited `KACHE_MAX_SIZE`, like any other `KACHE_*`
  variable outside the verified Oxide-managed environment, still makes Oxide
  bypass Kache and say why.
- **Status.** `oxide status` names the limit and its source: the value and the
  config file it came from, or Kache's default when Oxide sets none.
  `oxide status --json` keeps `schema`, `internal` and `removable` as they were
  and adds `compiler_cache`: `mode` (`auto` or `off`), `state` (`kache`, or why
  the cache is not in use), `store` and `limit`. `limit` is `null` unless Kache
  is in use; otherwise `{"bytes": <n>, "source": "config"}` or
  `{"bytes": null, "source": "kache-default"}`. Status reads the config as it
  is: until the next build rewrites it, a changed size is not yet in the file.
- **Relation to the pool and the host reserve.** The limit bounds Kache's
  registered store bytes only. It is not part of `[pool] budget`, which governs
  slots, and neither limit counts the other. Files the store shares with a slot
  free nothing when evicted, so disk use can stay above the limit. The host
  reserve still applies to the volume as a whole: no pool is created below
  20 GiB free and a running build is stopped at 22 GiB free, whatever the cache
  limit. Kache's own free-space recovery (below 10 GiB free) sits under that
  reserve. Oxide does not add the limit, the pool budget and the reserve up, so
  choose a limit the volume can hold beside both.
- **Rollback.** An Oxide without this setting refuses every command that reads
  the config when the key is present: it reports `invalid config`, `unknown
  field` and the name `max_size`, and `--version` and `--help` still work
  (observed with 0.9.11). Remove the line, or point `OXIDE_CONFIG` at another
  file, before rolling back.

**Changing the size.** There is one daemon per store whatever its limit, so a
change is made on that daemon and no second daemon starts. Each build's
`prepare` rewrites the private config when it differs from the expected one
only in the `local_max_size` line (a write to a temporary file and a rename, so
a reader never sees half a file); a config that differs in anything else is
still refused. Kache's own config reload then replaces the daemon (Kache 2.5.0,
documented under "Updates and config changes"): the daemon checks its config
every 15 seconds and, once it has changed, waits until no request is running,
drains and exits. Kache says plainly that a daemon busy at every check keeps
its old settings, and a forced restart gives running requests 12 seconds, which
can cut a compile short. So Oxide makes the quiet moment instead of waiting for
one:

- When `prepare` replaces a config under a running daemon (a socket is there),
  it also leaves a marker, `.oxide-changeover`, in the runtime directory. It
  holds the time the wait ends, ten minutes ahead. The shim checks for the
  marker before every compiler invocation. An invocation that finds it waits,
  restarting the daemon as it always does, until the daemon is replaced (a
  socket newer than the marker, compared in whole seconds), gone (no socket) or
  the marker is removed, and then goes ahead and removes the marker.
- Compiles that are already running are not touched: they finish, with the
  output they would have had. Once they have, no new request arrives, so the
  daemon is quiet at its next check, reloads, and the waiting invocations start
  it again with the new limit. The wait is therefore as long as the longest
  compile that was running at the change plus up to 15 seconds, and a limit
  change on an idle host costs the next build up to 15 seconds. Nothing is
  cancelled, retried or compiled twice.
- A compile that runs longer than the ten minutes outlasts the wait. The daemon
  is then still the old one, and letting new work through to it would keep it
  busy for as long as the work lasts. So from then on an invocation does not
  wait and does not use the cache: it runs its compiler directly, with the
  same output, and does not talk to the daemon (one in eight still starts it, in
  case it died). Those compiles are not stored. The running compile is
  untouched, the daemon goes quiet as soon as it ends, and the first invocation
  after the daemon is replaced removes the marker and uses the cache again.
- Builds of an earlier Oxide that are still running when the limit changes
  invoke the earlier shim file (`shim-v6`), which knows nothing of the marker.
  When it makes the marker, `prepare` first replaces each earlier shim in that
  runtime, for the same cache program, with a two-line script that runs the
  current shim (a rename, so a running invocation is not cut off), so those
  builds wait and fall back like the rest. Files of another owner, mode or
  program are left alone. An older Oxide that later finds its own shim replaced
  this way fails its private-state check, as it does for any unexpected shim
  content, and builds without Kache; deleting the runtime directory
  (`ok-<uid>-…` under the machine-wide short root) while no build runs puts it
  right. That follows from the verification code and has not been tried.
- Until the daemon is replaced it holds the old limit, and the only things that
  can make it sweep to it are bounded. A compile that began before the change
  read the old size when it started, and when it stores an entry it may ask for
  one sweep (at most one every five minutes for the whole store, only past 110%
  of the old size); every invocation that starts after the change reads the new
  file and asks for nothing of the kind, so this lasts as long as the compiles
  that were running at the change. The daemon's six-hour timer is the only
  other starter of a sweep a local daemon has; it can fire in that time only if
  its six hours fall inside it. A sweep ends at 90% of the old size and nothing
  sweeps again until the store has grown past 110% of it, and the replaced
  daemon sweeps to the new limit only.
- Builds that started before the change use the same daemon, and the shim they
  run pins no size, so they follow the file too. No build keeps a daemon with
  the old limit alive, and nothing restarts one with it.
- A sweep removes entries only once the store passes 110% of the limit (down
  to 90%), and only when a build stores an entry or on the daemon's six-hour
  timer, which also fires once at start. `gc.lock` allows one sweep at a time
  and a sweep rechecks recent use before it removes an entry, so a build
  either keeps the entry it is restoring or misses and recompiles. Lowering the
  limit makes the restarted daemon sweep down to 90% of the new size soon after
  it starts, in the background; until it restarts, the old, larger limit trims
  less than the new one will.
- Tested with real Kache on a private store, in four parts. A daemon at 1 MiB
  sweeps once the store passes 110% of it; after the config is changed to 1 GiB
  the same daemon reloads while builds through the shim keep succeeding with the
  same output, and a build through the pre-change shim that then stores another
  entry triggers no sweep. Two compiles are held in flight across the change
  while new builds keep arriving without a pause, some through a copy of the
  previous version's shim: the new builds wait, the daemon stays the old one for
  as long as either held compile runs (well past Kache's 15-second check), the
  compile that began under the old size causes the one sweep described above and
  nothing else sweeps to it, both held builds finish with the right output, and
  after they end the daemon reloads, reports the new size, serves the queued
  builds and still has the held builds' entries. (Without the forwarding, the
  previous version's builds went straight on, 32 of them in the time the new
  ones waited.) With a wait of four seconds and a held compile that outlasts it,
  builds go on uncached and correct, the daemon stays the old one and nothing
  sweeps to the old size, then the daemon reloads once the compile ends and the
  marker goes. The shim's wait is also run on its own against a stand-in
  `kache`: it holds while the marker is newer than a live daemon's socket, goes
  ahead when the socket is replaced, the marker is removed or there is no
  daemon, and runs the compiler directly, leaving the marker, once the marker's
  time has passed.

Two Oxide invocations that keep disagreeing about the size over one pool (for
example two `OXIDE_CONFIG` files) take turns rewriting the one config at every
build start, and the daemon follows whichever wrote last, restarting each time
and holding the builds that start meanwhile for it. Keep one value per pool. An Oxide without this setting does
not rewrite the file and, finding a limit in it, builds without Kache and says
why.

**Large stores.** Kache's documentation states no maximum store size and no
timings. What it documents is the daemon's index upkeep: it checks the index
60 seconds after starting and then every 5 minutes, and compacts it with a
`VACUUM` only when its free pages reach 64 MiB and a quarter of the file; that
runs on a quiet machine only while the live index is at most 8 GiB (1 GiB at
shutdown or on a machine that is never quiet) and needs free disk of about
twice the live index. A live index above 8 GiB is never compacted
automatically; Kache says to run `kache doctor --repair` with no build running.
Oxide has one timing from the live default store on 2026-12-23, which held
about 150 GB against its 100 GiB limit with a 10.8 GB index: the last clean-up
took 24 s. A 300 GiB store may hold about three times as many entries as a full
100 GiB one; that is an inference, not a measurement. No load test was run on
the live store.

### Apple launcher SDK variables (macOS)

On macOS, Apple's `xcode-select` stub launchers (such as `/usr/bin/python3` and `/usr/bin/git`) inject a four-variable signature into child processes whenever `SDKROOT` was unset or empty:

- `SDKROOT` set to `/Library/Developer/CommandLineTools/SDKs/MacOSX.sdk` (when Command Line Tools are installed) or `<developer_dir>/Platforms/MacOSX.platform/Developer/SDKs/MacOSX.sdk` (on Xcode-only hosts without Command Line Tools)
- `CPATH=/usr/local/include` (or `<existing>:/usr/local/include`)
- `LIBRARY_PATH=/usr/local/lib` (or `<existing>:/usr/local/lib`)
- `MANPATH` starting with one or more blocks of `<SDKROOT>/usr/share/man`, an optional `<developer_dir>/Platforms/MacOSX.platform/usr/share/man`, `<developer_dir>/usr/share/man`, and `<developer_dir>/Toolchains/XcodeDefault.xctoolchain/usr/share/man`, followed by `:` and any pre-existing `MANPATH`.

When Xcode is selected, that leaked Command Line Tools `SDKROOT` causes Kache's `xcrun --sdk $SDKROOT --show-sdk-version` lookup to spawn a failing `xcodebuild` on every linked crate and splits Kache cache keys from plain-shell builds.

On macOS, when `DEVELOPER_DIR` is unset or empty and all four inherited variables match that launcher signature (without spawning `xcrun` or `xcode-select`), Oxide removes `SDKROOT` and restores `CPATH`, `LIBRARY_PATH` and `MANPATH` (removing them when purely launcher-injected, or stripping only the launcher's appended/prepended segment when the caller had a prior value) for leased Cargo builds, `oxide exec` tools (which inherit Oxide's Cargo and Kache build environment), and the shared Kache daemon's allowlisted `SDKROOT` (oxide#541). Plain-shell builds, leased `oxide run`'s executed program (only its Cargo build phase is sanitized; inside a Barge slot, Oxide runs `cargo run` directly after applying the recipe, so the binary Cargo starts inherits the sanitized environment), passthrough commands, non-macOS platforms, any partly matching set, and any other `SDKROOT` value are untouched.

**Keeping a deliberate `SDKROOT`:** setting `SDKROOT` explicitly in a plain shell — or before invoking `/usr/bin/python3` or `/usr/bin/git`, even to `/Library/Developer/CommandLineTools/SDKs/MacOSX.sdk` — is preserved automatically because Apple's launcher leaves `CPATH` and `LIBRARY_PATH` alone when `SDKROOT` is already set. If all four variables are genuinely set on purpose, setting `DEVELOPER_DIR` (for example `DEVELOPER_DIR=/Library/Developer/CommandLineTools`) keeps all four untouched.

## Child temporary files

Before any writer starts, a leased command decides
once for its whole child tree:

- An inherited `TMPDIR` is kept, as its canonical path, when it is an existing
  directory writable by this user and either on the pool payload's device or on
  neither the root nor account-home filesystem. Root covers the boot filesystem;
  account home covers macOS's separate data volume and a separate Linux home.
  This is a conservative filesystem-device proxy, not physical-drive detection.
  If either internal device cannot be identified, only the same-device rule
  applies. On an internal pool, keeping same-device temp adds no internal-drive
  writes compared with slot scratch. Oxide creates nothing in the inherited
  directory and never cleans it. Cargo and rustc have no Oxide-imposed same-device
  temp requirement; the session broker's short-socket fallback handles long paths.
- Otherwise the command gets one Oxide-owned `0700` directory, `<slot>/scratch`,
  removed at release. Its marker is bound to the slot's incarnation. A later lease
  of the same slot reconciles it. Any other leftover is kept and reported.

`TMPDIR`, `TMP` and `TEMP` are set to the chosen value for children only. Oxide's
own directory is refused before spawning when its path is over 91 bytes, because
a Unix-domain socket inside it needs a short path. An inherited `TMPDIR` is kept
at any length. A [session broker](session-broker.md#socket-path-length) then binds
in a short private fallback when its socket path would be too long. With
`OXIDE_VERBOSE=1`, the summary says `temp: inherited <path>` or
`temp: oxide <path>`. For `test`,
`nextest run` and their direct Cargo forms under `exec`, when Oxide moves build
temp to the slot, it restores each usable caller temp variable for test binaries
through a target runner. If caller `TMPDIR` is unusable, any Cargo runner is
configured, or a configuration layer or host target cannot be inspected, tests
keep slot temp and Oxide emits a default warning explaining why (while routine
`temp:` paths appear with `OXIDE_VERBOSE=1`);
Oxide does not replace or chain that runner. Doc-test execution also uses the
caller temp when the runner is injected. Doc-test compilation, build scripts,
proc macros and `oxide run` programs keep the selected build temp, except
that a released converted run substitutes a private run directory for owned
slot scratch. An inherited temp directory continues to be used as-is.

## Storage and space management

- **Backend:** `directory-budget-v1` is the only internal backend. Its default path
  is `~/Library/Caches/oxide/build-pool` on macOS and
  `$XDG_CACHE_HOME/oxide/build-pool` (or `~/.cache/oxide/build-pool`) elsewhere.
  The control root (ledger, leases, state, registrations) lives inside the pool.
- **Soft budget:** 100 GB (decimal) by default. The effective value comes from
  `OXIDE_POOL_CAP`, then `[pool] budget`, then the default. A removable pool uses
  the budget recorded at its registration. Admission evicts whole idle slots until
  the pool is under budget. If only held slots remain, admission reports `Full`.
  The budget is not a quota. A running build may pass it.
- **Accounting:** each walk is bounded. Incomplete measurements leave the
  slot's size unknown, so these measurements cannot justify byte-pressure
  eviction or a grant. Warm reuse can use an owned compatible slot without a
  size walk. Fresh-slot admission prepares missing idle sizes and custody
  outside both locks, then verifies the observations against the current ledger.
  See [admission observations](local-lease.md#admission-observations-oxide317).
- **Host reserve:** no real pool is created below 20 GiB of free space. The ordinary
  test suite enables a debug-only `test-fixture-pools` feature that substitutes
  the creation and watchdog thresholds only when the pool resolves inside the
  validated `OXIDE_TEST_INTERNAL_ROOT`. The root must be canonical, absolute,
  outside the checkout, and not a filesystem root; symlink escapes are excluded.
  Ordinary builds do not enable the feature, and release builds exclude the seam
  even if enabled. Explicit free-space and watchdog injections for reserve tests take precedence.
  A supervised build samples the pool filesystem about once a second. At 22 GiB free (the 20 GiB
  reserve plus a 2 GiB margin) it stops the owned process group. The stop is an
  ordinary failed command: TERM, a grace period, then KILL, applied only to the
  owned group. The lease is released only after positive closure. The margin is a
  best-effort bound, not a guarantee against faster writers.
- **Barge:** Barge owns roots, bytes, holds, pins, pressure pruning and
  marker-checked trash. Eviction is whole-root, under Barge's exclusive lock with a
  pin recheck before rename. Trash never follows symlinks or crosses filesystems.
  There are no per-entry journals. Unknown legacy roots are retained.
- **Retired:** `apfs-sparse-image-v1` pools refuse with a retirement message and are
  never locked, attached, written or removed. `status` reports them as legacy.
- **Config file:** `config.toml` in the platform config root
  (`~/Library/Application Support/oxide/config/config.toml` on macOS,
  `$XDG_CONFIG_HOME/oxide/config.toml` elsewhere). `OXIDE_CONFIG` selects another
  absolute path. It holds machine settings only, at most 64 KiB, and unknown keys
  refuse:

  ```toml
  [pool]
  path = "~/Dev/oxide"   # absolute, no . or .. components
  budget = "100GB"       # or a byte count
  max_active = 3         # integer from 1 to 32

  [compiler_cache]
  mode = "auto"
  max_size = "300GiB"    # optional; 5 GiB to 16 TiB; unset leaves Kache's default
  ```

- **Environment:** `OXIDE_POOL` selects the pool path. `OXIDE_POOL_CREATE=1`
  allows creation at an explicit path (or one inside `OXIDE_TASK_SCRATCH_ROOT`).
  `OXIDE_POOL_CAP` sets the budget. `OXIDE_MAX_ACTIVE` sets the host limit. The
  precedence is environment, then config file, then default. Sizes are whole bytes
  or whole decimal or binary units from 1 MiB to 16 TiB.
- **Path refusals:** a `.` or `..` component; a path inside a Git work tree; a
  path under `/Volumes` unless it is a registered removable volume; an unknown
  identity. An absent pool named by `OXIDE_POOL` refuses rather than being created
  silently.
- **Account home:** home-derived paths use the account's passwd home, not `$HOME`.
  A test harness that overrides `HOME` still reaches the machine's pool. When the
  two differ and the default pool is used, a notice says so. `status` prints a
  `home:` line.
- **Time Machine:** the cheap `tmutil isexcluded` check runs first. A pool inside
  an already excluded parent (a scratch volume, for example) is excluded through
  inheritance, so `tmutil addexclusion` — about eleven seconds on this host — is
  skipped. Only a genuinely included root pays for it. `tmutil isexcluded` must
  then confirm the result before a build writes; failure or an unknown result
  refuses before Cargo runs. Spotlight is not changed, and `status` says so.
- **Recorded pools:** the state directory records the newest 16 pools. `status`
  lists pools at other known paths as orphaned. Nothing reclaims them.
- **Explicit release:** `oxide pool recover-interrupted <slot>` releases an
  interrupted slot. Legacy quarantined generations without cooperative Barge
  hold history remain retained.

## Removable build volume

- **Registration:** `oxide pool register-removable <mount> --reserve <size> --cap <size> [--mode ephemeral|permanent] [--payload-dir <rel>] [--outputs-dir <rel>]`.
  The default mode is `ephemeral`. `oxide pool set-mode <ephemeral|permanent>` may
  run while the drive is absent. The registration file is Oxide's user policy
  (mount, UUID, mode, reserve, budget, payload and outputs directories). It is
  imported into the pool's Barge account. A different UUID or path refuses.
- **Layout:** the payload directory (`payload_dir`, default `oxide-pool`) and the
  outputs directory (`outputs_dir`, default `oxide-outputs`) are clean relative
  paths under the volume root, up to 8 names deep, which may be nested such as
  `builds/oxide/pool` and `builds/oxide/outputs`. They must differ and neither may
  contain the other. Each component is walked through the verified volume
  descriptor with no-follow and same-device checks. Registration version 3 records
  both fields. Versions 1 and 2 read with the defaults and keep working unchanged;
  the next write publishes version 3. A journal left by an interrupted move
  from an older Oxide blocks registration reads.
- **Selection:** when a build starts, the drive is selected only if it is mounted,
  its registered UUID matches and it is writable. Selection does not repeat the
  boot-container or APFS-role checks; registration runs those, and the registered
  UUID pins the volume. Positive absence falls back to the internal pool with a
  warning. An unknown or different identity refuses and never falls back. A
  permission failure refuses startup and says access was refused. For `EPERM`,
  Oxide says macOS may be blocking the app that started the command and the
  refusal can clear by itself. Check the app under System Settings >
  Privacy & Security (Full Disk Access or Files and Folders > Removable
  Volumes). To capture evidence while it is available, run
  `log show --info --last 5m --predicate 'process == "tccd"'`.
  `EACCES` carries the OS error without the macOS hint. Other failures keep
  their reason, including a failed UUID query on an open descriptor. Free
  space below the reserve starts Barge's reserve pruning and never refuses
  selection. The floor refuses admission only when that space cannot be
  recovered. A running command never switches volumes.
- **Registration failure:** paths whose creation by the failed attempt cannot be
  established are retained and reported for inspection before another attempt.
- **Modes:** both modes use the same checks. `ephemeral` keeps final outputs local.
  `permanent` places them on the drive (see [final outputs](#final-outputs)). A
  permanent drive that cannot be used produces a warning before admission, with the
  reason.
- **Surprise removal:** the watchdog binds the registered mount point, device
  and kernel filesystem ID before the child starts, alongside the volume UUID.
  It samples once per second. On `EPERM` or `EACCES` it reads the kernel mount
  table without opening the path. When the bound mount point, device and
  filesystem ID still match, the group keeps running. Oxide prints one warning
  per refusal episode with the UTC time and OS error (`EPERM` includes the same
  privacy hint as selection) and one notice when access returns.
  A missing or changed mount, an unverified mount table, or any other failed
  sample stops the group on that sample with TERM and escalates to KILL if
  necessary. The stop report says the volume is gone only for observed absence
  or replacement. It reports refused access with the OS error and explains when
  a mount could not be checked. A slot whose writer closure is unknown stays
  held or quarantined. `recover-interrupted` can release an interrupted slot.
  Legacy quarantined generations remain retained. A removable slot is flushed
  before it goes idle. The flush runs outside admission under the slot's record
  lock, and its outcome is recorded under admission (see
  [local lease](local-lease.md#commands)). A failed flush, including when access
  is still refused, leaves the slot held.
- **Previous registrations:** a registration under another pool's control root is
  never moved, adopted or removed. `register-removable` refuses while one exists
  or while the payload directory is not empty.
- **Describe:** `oxide pool describe --json` (see [status](#status-and-inspection))
  reports the registration without writing anything, including the `payload` and
  `outputs` paths on the volume. Its eligibility probe is the kernel binding a
  build's selection makes, so it runs no `diskutil` and costs a few milliseconds.
  `--verify-container` adds the `diskutil` APFS container and role recheck that
  registration makes.

## Final outputs

Final outputs are the binaries and artifacts Cargo writes under
`CARGO_TARGET_DIR`. Checkout outputs stay in `<workspace>/target` in
`ephemeral` mode. In `permanent` mode, Oxide's profile links point at the
registered drive. Remote `--platform` builds follow the same member-link rules
when returning verified artifacts: existing owned links (including
`<triple>/<profile>`) are verified and written through, absent unrecorded
profile members are linked in permanent mode just as a local build would,
existing real directories stay local, and unowned symlinks refuse without
being followed.

Local leased `oxide test` and `oxide nextest run` put final test artifacts
in `<slot>/test-target`, protected by the same exclusive hold as their test
executables. Cargo can unlink a checkout binary when it publishes a replacement
from another slot, so integration tests need their own copy for the whole run.
Slot eviction reclaims these artifacts along with the intermediates.
Compile-only `--no-run` keeps publishing to the checkout.

An integration test that uses `env!("CARGO_BIN_EXE_<name>")` embeds its
companion binary's output path in the test unit. This repository's integration
tests resolve those binaries at run time instead, so their test code no longer
embeds that slot-specific path. Leased test binaries land in
`<slot>/test-target`.
Leased tests share slots with commands that provably compile no test unit:
`check` and `clippy` (which record a placeholder path and are never reused by a
test), and `build` and `run` without `--tests`, `--test`, `--benches`,
`--bench` or `--all-targets`. After such a `build`, `test` reuses the build's
slot and its dependency and workspace units; only the test profile's units
compile. Every other command (`test --no-run`, `bench`, `build --all-targets`,
`exec`, an external subcommand) keeps slots of its own.

- **Layouts.** The current (profile) layout keeps `<checkout>/target` as a real
  directory. Oxide-owned links sit at its profile members (`debug`, `release`,
  `<triple>/debug`, `<triple>/release`), and each member points at its own subpath
  of one owned root. Cargo's top-level files, `target/tmp`, `target/doc` and
  other tool directories stay real. The older whole-target layout makes
  `<checkout>/target` itself a link; checkouts switch to the profile layout via
  `oxide outputs detach` followed by `oxide outputs adopt`. A member link points
  at its approved subpath only.
- **Roots and marker.** A root is `<mount>/<outputs_dir>/<project>-<checkout id>/`
  on the registered volume (`outputs_dir` is `oxide-outputs` unless the
  registration names a nested directory such as `builds/oxide/outputs`), or the local fallback
  `<checkout>/.oxide-outputs/local/`. When a checkout path is reused, its new
  roots have a random suffix on either volume. Each root carries `.oxide-output.json` (the
  checkout, its id, the project label, the kind, the volume UUID and the creation
  generation). A link is owned only when it points at a real directory with this
  checkout's marker. A foreign link is never followed, adopted, swapped or cleaned
  through.
- **Receipt.** `<internal pool>/oxide-managed/outputs/<checkout id>.json` is a
  strict, bounded document. It holds the committed selection and generation, a
  bounded history of at most eight roots, or one prepared transition. An unknown
  version or field refuses. New profile receipts use `oxide.outputs.transition/4`.
  Version 3 profile receipts remain readable in their original format. A link
  commit upgrades them when it can record the workspace directory. Version 2
  whole-target receipts keep their format through relinks. Explicit detach and
  adopt switches them to the current profile format.
- **Git prerequisite.** Before the first link is published, Git must positively
  ignore each member path (`target/debug`, `target/release`, and so on). A rule
  such as `/target`, `target` or `target/` covers them. A tracked or negated path
  is not covered. Explicit adoption refuses, naming the fix. Automatic conversion
  instead leaves the checkout unconverted, with one notice. `oxide init` adds
  `/.oxide-outputs/` for the local fallback root, leaves other ignore rules alone,
  and never adds `target/` rules.
- **Automatic first conversion.** A leased build converts a fresh checkout only
  when all of these hold: the selected pool is the permanent drive, the drive is
  usable now, the checkout has no receipt of any state, and `<checkout>/target` is
  absent (a dangling link counts as present), and the checkout is not known to be
  on the registered drive's volume. Oxide compares device identity, not path
  prefixes; if identity is unavailable it still converts. Skipping conversion
  leaves no receipt or destination in the slot key. A checkout positively identified
  on the permanent drive stays unconverted without a build warning; `oxide outputs
  status` and `oxide status` explain why. Other unconverted checkouts keep the
  existing one-line warning, which mentions explicit adoption. Already adopted
  checkouts stay adopted; use `oxide outputs detach` to opt out. Explicit adoption
  remains available on the drive. The conversion creates the profile
  layout under the barrier and the admission lock, moves no existing output, and
  prints `oxide: auto-adopted <target> -> <root> …` once.
- **Explicit commands.** `oxide outputs status` and `oxide outputs plan` are
  read-only. `plan` prints bounded JSON (`oxide.outputs.plan/2`) and writes nothing.
  The checkout-scoped `outputs` commands (`plan`, `status`, `adopt`, `detach`,
  `cancel-reservation`) accept `--manifest-path` and otherwise resolve the one
  Cargo workspace the Git root's `AGENTS.md` block covers when Cargo finds no
  manifest from the working directory, with the same notice and refusal as
  leased commands. That is the checkout `oxide status` and a build record.
  `oxide outputs adopt` converts a missing or empty real target (or a detached
  checkout). `oxide outputs detach` restores a real empty
  `target` and keeps every root and its bytes, and handles legacy whole-target
  checkouts so they can switch via `detach` then `adopt`. It is the per-checkout opt-out in
  either mode. Creating a real empty `target` before the first build does the same
  thing. `oxide outputs cancel-reservation` drops this checkout's unused reserved
  nonce under the same barrier and binding lock, so the next build reserves afresh.
- **Transitions.** A relink is write-ahead. It records `prepared`, creates the
  destination root and marker, creates a sibling link, renames it onto `target`,
  and then records `committed`. It waits for other commands in the checkout to stop
  running Cargo. After a crash, the next permanent-mode leased command replays the
  prepared transition under the checkout's binding mutex and the cross-pool custody
  rule. If nothing was published, it rolls back to the committed state. If the
  sibling is live, or the rename finished, it commits after the full root checks.
  A foreign or changed path, or unknown custody, stops with everything kept.
  `oxide outputs status` shows a pending transition as state.
- **Downgrade fence.** Before the first link, `adopt` writes the forward-only
  `owned_outputs` fence into both pools' state. Older Oxide builds refuse the pool.
  The fence is never cleared.
- **Deleted target.** A committed profile checkout whose `target` was deleted gets
  that real directory recreated, and its member links republished into the same
  root. Only the receipt's generation advances. A file or link named `target`
  refuses.
- **Recreated checkout.** The receipt records the workspace directory's inode
  and creation time. Ordinary edits, Git operations inside the directory and
  deleting `target` preserve that evidence. Creation time distinguishes an
  inode reused by the filesystem, and the inode distinguishes directories
  born in the same clock tick. This also works without Git metadata. A move
  away and back can preserve the same directory. A move to a different
  canonical path uses that path's receipt. A backup restored into a new
  directory normally has different evidence. A restore in place or a
  snapshot that reproduces both facts can retain the old identity.
- When both observations are available and differ, Oxide retires the previous
  selection under the checkout barrier and binding lock before it keys a
  slot. Its old roots stay intact and eligible for ordinary pruning. A missing
  target can receive new owned links on the selected permanent drive, or in
  a new local fallback root if the previous selection was local and Git
  ignores the new root. The first-link Git checks still apply. If automatic
  conversion is ineligible or interrupted before linking, the replacement
  can build with a real target. Explicit `oxide outputs adopt` can select a
  fresh owned root. A restored link at a recorded placement or a non-directory
  `target` must be removed before the replacement can proceed.
- An older receipt without directory evidence, or an observation without
  usable inode and creation time, retains the path-based behaviour. A profile
  link commit can record the current directory when its receipt lacked
  evidence. Until then a missing target can still reattach to the old root.
  Unknown writer custody still refuses all replacement.
- **Slot keys.** The destination is part of the slot key. A linked member and a
  real member never share a slot. Relinking to the same root keeps the key.
  The first build for a replacement owned root keys directly for that root.
  It needs a new slot because artifacts from the previous slot can refer to
  the previous output root. Later builds can reuse the replacement's slot.
- **Limits per command.** At most eight members per command and 32 per receipt. A
  non-empty real member directory is used locally, with a notice. An empty real
  member converts only under an explicit `adopt`.
- **Custody.** Create, relink, detach and clean each wait for all
  checkout writers, with positive closure across pools. Unknown writer custody
  refuses, and nothing is downgraded to "clear". A released converted run
  executes its private snapshot after giving up output custody. When a
  converted run keeps its lease, it runs from the real root under the removal
  watchdog.
- **Removal.** If the volume vanishes during a build, the build fails through the
  removal path. Links are never swapped mid-command, and neither root is copied or
  deleted. The next command transitions once the checkout is quiet. An unknown or
  contradictory state refuses.
- **Pruning.** A checkout is gone only when its nearest existing ancestor is readable on the
  recorded checkout volume and looking up the next component returns not found.
  Symlinks in the recorded checkout path, inaccessible ancestors and absent or
  mismatched volumes remain unknown, including for idle-TTL expiry.
  A surviving checkout's outputs expire after seven days without a Barge hold,
  configurable through `[outputs] idle_ttl_days`. Age comes from Barge's last
  activity timestamp or the root's creation time when no activity is recorded.
  Unknown volume, ownership or writer custody keeps the root. A live hold,
  pending transition or live reservation protects the root.
- **Root identity across remounts.** A recorded device number (`st_dev`) names
  one mount session: macOS assigns a new one each time a removable volume is
  mounted. A root on a removable or external volume therefore stays the same
  root after a remount when its recorded volume UUID, inode, Barge ID and marker
  digest still match. An inode match on another or unknown volume UUID refuses.
  A checkout-local root records no volume UUID, so its device still must match.
  A pass that re-establishes a root this way lists it, and applying the plan
  records the root's current device under the registry writer lock. Eviction
  compares the device exactly within one pass, so a plan taken before a remount
  is refused and must be previewed again.
- Leased commands hand expiry to a detached worker. The worker claims at most
  one attempt per hour per internal pool and starts at most 64 evictions. A pass
  runs three steps. It enumerates accounts and area records first; that step is
  cheap, so it is bounded by the pass's whole allowance and never inherits the
  listing window's stall. It then lists areas within a ten-second window, always
  at least one, so its listing position moves even when that window is already
  spent. Finally it examines roots within a further ten seconds that start when
  listing ends. Area listing is per-root work on the storage volume, so a slow
  listing cannot consume the time set aside for examining roots. It inventories
  existing Barge output areas for marked roots, including those missed by a full
  registry. It takes the checkout's use and binding locks without waiting. The
  registry compacts moved and positively absent roots and clears row-limit
  incompleteness when space returns. Scanning, eviction and compaction run
  outside the admission and pool locks. A later background attempt sweeps Barge
  trash left by an interrupted eviction.
- **Bounded passes resume at two positions.** A root preview is a snapshot of one
  pass. A pass lists a window of areas, then examines their candidate roots in a
  stable `(path, id)` order, wrapping once. It publishes both positions as a
  cursor in `.prune-cursor.json` under the internal pool's `outputs/` directory:
  the last root it examined, and the last area whose window it finished. The
  next pass resumes after both. The window advances only once every candidate it
  offered was examined, so a root can never be skipped: while anything is
  deferred, the same window is listed again and the root position continues
  through it. Roots Barge refused do not hold the window back. An area that
  cannot be listed is reported as an unreadable inventory and the window still
  moves on, because a permanently unreadable area must not stall every later
  one; the walk retries it on its next cycle. A missing or unreadable cursor only
  restarts the walk; it never grants or removes authority.
- **Every application attempts at least one root.** The absent-root scan that
  settles rows for roots removed outside Oxide runs first and has its own slice
  of the application window, so a slow scan cannot take the time set aside for
  eviction. Even with no time left, an application still attempts its first
  planned root, the way a listing pass still lists one area: a pass that settles
  nothing would re-offer the same prefix forever and free nothing. When the apply
  deadline stops a plan part-way, the pass keeps the listing window it had and
  resumes after the last planned root it attempted, so the roots nobody offered
  are re-offered before the walk moves on. If a cut ever lands before the first
  attempt, the pass restarts from the root position it began at, so the roots the
  preview examined are offered again rather than skipped.
- **A preview states its coverage.** The plan document
  (`oxide.outputs.barge-prune/4`) carries `coverage.examined`,
  `coverage.deferred` and `coverage.inventory`, and `oxide outputs prune
  --dry-run` prints the same on stderr: either `examined N output root(s)`, or
  that the plan is partial with how many roots it examined, how many it deferred,
  and why it could not account for every area. `coverage.inventory` names that
  cause: `window` when the time budget ended the listing, `account-cap` when the
  account limit did, and `unreadable` when an account or area could not be read
  or listed. It is set by a cut during enumeration as well as by a listing
  window that did not cover every declared area, so a cut can never be reported
  as a complete plan. An area whose parent cannot be canonicalised — an absent
  volume — is left out without a gap, because its roots are not reachable at
  all. A partial plan stays valid for the roots it names; it never claims to be
  the whole set.
- **Cost.** Each area is listed once through Barge's byte-free listing, which
  already reads markers, pins, holds and activity. Examination then reads each
  root's marker once for both identity and digest, reads the removable
  registration once per pass instead of once per root, and memoises checkout
  states for the pass so roots sharing a checkout do not repeat the volume and
  ancestor lookups. `--plan` does not re-scan: it re-verifies each named root's
  marker, area, activity, checkout location and writer custody under the
  checkout locks before evicting it.
- `oxide outputs prune --dry-run` previews the same candidates without writing
  and prints a SHA-256. It examines every candidate, so it never reports a
  complete plan from a partial walk; its explicit budget only stops a wedged
  volume. `oxide outputs prune --plan <file> --plan-sha256 <hex>`
  applies that exact plan, with identity, activity and custody checks before
  eviction. A historical registry with non-empty `intents` or
  `cancelled_overflow` refuses. A kept root or a failed trash deletion makes
  `--plan` exit 1. A root moved to trash is retired even if deletion fails.
- Before a selected root moves, Oxide records which receipt selections can
  recover. The next build rechecks the exact dangling links and relinks them
  under checkout custody to a fresh owned root before keying its slot. Preparation
  and running commands hold a shared checkout use lock so expiry cannot intervene
  between planning and taking Barge's running holds.

## Clean

`oxide clean` removes the checkout's private outputs and slot affinity. It never
deletes a shared slot; `--slots` retires only slots used solely by this checkout.
Plain `cargo clean` must not be used: with Oxide's storage environment it would
delete the shared build directory.

- **Whole-target clean** (no `-p`, `--workspace`, `--doc`, `--profile` or
  `--release`) is planned and performed by Oxide, not by Cargo. It waits for active
  commands in the checkout and blocks new ones while it runs. Afterwards it drops
  this checkout's slot affinity. Shared slots stay intact until eviction.
- **Plan:** one enumeration, parents first. Symlinks are listed, never followed.
  Another filesystem under the target, an unreadable directory, more than
  1,000,000 entries or depth 256 refuse rather than truncate. A symlinked target
  refuses. So does a pool located inside the target, checked by path, real path and
  device/inode.
- **Ownership:** each top-level entry must match Cargo's layout: the cache tag,
  `.rustc_info.json`, `doc`, `cargo-timings`, `tmp`, `package`, `.metabuild`, and
  the rustdoc and future-incompat report files. A profile directory qualifies only
  when it holds `.cargo-lock` or `.cargo-build-lock`. A target-triple directory
  qualifies only when it holds such profile directories. Anything else is foreign.
  Foreign entries refuse, naming the first 20, unless `--include-foreign` is given.
  That flag authorises only enumerated entries, never a symlink's referent.
- `--dry-run` prints every planned path and changes nothing. A real clean plans
  again under the barrier and removes exactly the planned paths, children first. A
  path that changed type or gained unplanned content is left in place. The command
  then fails and keeps the affinity.
- Finder metadata is not tolerated. Content that appears after the plan is left and
  counted.
- **Selected clean** (`-p`, `--workspace`, `--doc`, `--profile`, `--release`) uses
  Cargo's own clean on the private target. `--dry-run` and `--include-foreign` refuse
  with a selection, because Cargo's selected dry run does not list every path.
- **Profile layout:** a whole clean keeps `target` itself, every owned member link
  and each real ancestor that holds one. It removes the payload around them. A
  retained triple directory is held to the same foreign-entry policy, and each
  foreign name is reported relative to `target`.
- A clean refuses while a relink is pending or writer custody is unknown.
  `--include-foreign` cannot override that.
- **Slot retirement** (`oxide clean --slots`) retires idle slots whose recorded
  users are only this checkout. It takes `--dry-run`, `--manifest-path` and the
  quiet, verbose, colour and offline flags. It refuses any target or selection
  flag, and it leaves the target and the checkout's affinity alone.
  - **Pools:** the internal pool and, when one is registered, the removable pool
    are both read. Each pool's ledger and control state decide its own slots, and
    a removable slot is named as such, since slot numbers are per pool. The
    checkout is the Cargo workspace root that `--manifest-path` resolves to,
    else the one workspace the Git root's `AGENTS.md` block covers when Cargo
    finds no manifest from here — the same root a build records, with the same
    one-line notice and the same refusal when several are listed. So a nested
    manifest that is a workspace member names the root. When the removable
    volume is away, its recorded slots are listed as kept with that reason;
    nothing there is evicted.
  - **Recorded users** come from the ledger alone: the slot's affinity checkout
    (cleared by a whole-target clean) and the checkout its last trusted compile
    origin names. A slot retires only when every recorded user is this checkout.
    A missing or untrusted origin, or a foreign one, keeps a slot that this
    checkout is recorded for and says why. A slot that no Oxide record ties to this
    checkout is not listed at all.
  - **Kept, with the reason:** a slot held by a command, abandoned, retired after
    a lost or failed removable flush, or with a pending recovery; a slot whose
    record lock is held; and a slot whose removable volume is away. Barge refuses a
    held or pinned root, so that slot is kept too.
  - **Retirement** is the library's idle eviction: the ledger row is dropped under
    the pool lock, Barge checks its hold and pin, and trash settles afterwards.
    Oxide then forgets the retired slot's control record. It adds no deletion of
    its own.
  - **Refusal:** a clean running for this checkout refuses before any change. The
    run holds the internal pool's admission lock from the refusal check to the
    last eviction in either pool, so no clean can begin between the two passes.
  - **Report:** each slot is listed as retired or kept. The summary gives the
    recorded bytes freed, and it names trash the settle pass could not delete. A
    dry run prints the same plan and changes nothing; Barge holds and pins are
    checked only by the real eviction.
  - **Limit:** a slot records one affinity and one origin. A checkout that borrowed
    the slot and was then superseded by a later compile leaves no trace, so this
    rule cannot see that earlier use.

## Cargo's artifact-directory lock

Cargo 1.100.0 holds `.cargo-artifact-lock` exclusively for the entire compile
when it needs to publish final artifacts. Its path is normally
`<checkout>/target/<profile>/.cargo-artifact-lock`. Explicit targets also
have their own profile directories beneath `target/<triple>/`. Two builds
sharing the checkout's artifact directory and profile serialize at this lock
even when their Oxide slots and Cargo build directories differ. Ordinary
`cargo check` skips the exclusive artifact lock unless it writes timings.
Leased tests that run from a slot's private target use that target's own
artifact directory. See Cargo's [lock implementation](https://github.com/rust-lang/cargo/blob/3acc79c0c841844675bc53a605922dbfc441e750/src/compiler/layout.rs#L285-L315)
and [compile setup](https://github.com/rust-lang/cargo/blob/3acc79c0c841844675bc53a605922dbfc441e750/src/compiler/build_runner/mod.rs#L418-L448).

For modelled checkout-output commands, Oxide reports
`waiting on Cargo's artifact-directory lock in <checkout>, held by <pid/command>`
when it observes a contending process group and can identify the holder with
`lsof` and `ps`. The line repeats after 30 seconds while the wait continues.
Cargo's own message covers waits whose holder Oxide cannot identify. The
wait is part of Cargo execution and counts toward its usual execution budget.

## Cargo's package-cache lock

Cargo holds `<CARGO_HOME>/.package-cache` while it works on the registry, and a
Cargo waiting for the lock says so only on its own error output. Oxide watches
the lock before slot admission and for the two commands that can wait on it, the
freshness probe (`cargo metadata`) and a leased command's Cargo, and does four
things:

- Before taking a slot (outside the admission lock), Oxide checks whether
  `<CARGO_HOME>/.package-cache` is held exclusively (`exclusively_held`). If it
  is, Oxide waits without holding a slot (a `--platform`-placed local fallback
  retains its reserved host permit) and prints one line naming the lock, its
  holders, the wait age and recovery guidance, kept separate from Oxide's
  slot-queue wording and repeated when the processes change (at most every 5 s)
  or every 30 s. When the lock frees, a line says so. The wait is bounded by the
  [limits below](#limits-and-progress) and interrupted by signals; a budgeted
  expiry prints the holder report, emits the `admission_deadline` outcome and
  exits 124 without leasing, while an unbudgeted expiry fails with exit 1 and the
  holder report.
- While a leased command's or freshness probe's process group has the lock file
  open and another process has it open too, Oxide prints one wait line naming
  the holders (and the mode they hold it in): each process's pid, its command
  (cut to 100 characters) and how long it has run, plus how long the waiter has
  waited, followed by short recovery guidance. The line repeats when the
  processes change (at most every 5 s) and every 30 s after that. When the wait
  ends, a line says so.
- A freshness probe separates lock waiting from probe work. Waiting counts
  towards the command's one lock wait, not the probe's 60 s allowance. That
  allowance starts at the first look that finds Cargo clear of the lock, each
  observed wait pauses it, and it never runs past the admission deadline. A signal
  still interrupts the wait. If it reaches a limit while another process holds the
  lock, the probe ends the command, with exit 124 for an admission deadline and 1
  otherwise. The message says plainly that Cargo's package-cache lock blocked the
  freshness check, names the lock, the holding mode and its holders, reports the
  whole measured wait and the limit it reached, and says no other slot was tried,
  because every slot sharing the Cargo home waits on the same lock. Other timeouts
  keep the ordinary refusal and try the next slot.
- Lock modes, checked on Cargo 1.100.0 (`3acc79c0c`) with fixture holders:
  `cargo metadata --offline --locked` takes `.package-cache` exclusively for its
  registry phase (a shared or exclusive holder blocks it) and never takes
  `.package-cache-mutate`. An ordinary `cargo check` takes `.package-cache`
  exclusively only for that brief phase, then holds `.package-cache-mutate`
  shared while it compiles, with `.package-cache` free; three checks whose build
  scripts slept 12 s finished together in 12.2 s, and a metadata call during one
  took 0.03 s. `cargo fetch` holds `.package-cache-mutate` exclusively while
  downloading, as the automatic cache cleanup does while it runs. A long probe
  wait therefore means a holder still in its registry or download phase, or
  a long queue of brief exclusive acquisitions, not a
  check that is merely compiling.
- `oxide status` prints the lock state under the Cargo home: `free`, or `held
  exclusively` with each process that has the file open, its command, its run
  time and the recovery guidance.

### Limits and progress

The wait before leasing and the wait inside the freshness probe are one wait.
Time between them, while the command leases a slot, does not count. An admission
deadline is the only limit when one is given. Without one, the wait ends when
either limit is reached:

- **120 s without progress.** The same process held the lock at every look.
- **10 minutes in all**, however often the lock changed hands.

Progress means that the lock was seen free, that this command's turn came, or that
no process holding it now is one that held it at every look since the last
progress. A process that merely has the lock file open proves nothing: waiters have
it open too. Oxide finds the holder at its ordinary samples (once a second before
leasing, every 200 ms in the probe):

- On macOS, among the processes `lsof` lists, by the flag the kernel sets on an
  open file when a `flock` is granted (`FWASLOCKED`, read with `proc_pidfdinfo`). A
  blocked waiter does not have it. The flag is undocumented and stays set until the
  file is closed; Cargo closes the file when it releases the lock.
- On Linux, by the write lock `lsof` reports.

When the holder cannot be identified (another user's process, a shared holder on
Linux, no `lsof`, or a changed kernel flag), that look is no evidence of progress.
The wait then gives up after 120 s without other progress, and the message says
that Oxide could not see who holds the lock. The same applies in the probe when the
lock is held but `lsof` cannot list anyone using it: Oxide cannot tell whether the
probe is waiting, so it counts the time as waiting, not as the probe's 60 s of work.

Before leasing, Oxide also queues for the lock as Cargo does: a thread blocks in
`flock` for a shared lock and drops it at once. Checking alone is not enough: a
waiting Cargo takes a released lock almost at once, so a check sees it free only when
nobody is queued. Oxide never holds a slot or the admission lock during this
wait.

If the probe has to wait, its slot depends on the holder:

- **The same holder for 5 s:** the probe stops, the slot goes back with its record
  unchanged, and the command waits before leasing again. Nothing in the slot has
  changed at this point, because the gate refreshes files only after the metadata
  call. The slot is not refused, so the command can lease it again and runs the
  whole gate again. A reserved host permit is used up by the first lease, as after
  any refused slot. This happens at most three times per command.
- **The lock keeps moving, or the wait is shorter than 5 s:** the probe keeps the
  slot. Its Cargo is already in the kernel's queue, and stopping it would lose that
  place and make the command queue again before and after the next lease. An
  ordinary metadata call takes less than 5 s.
- **Nobody can be listed:** the probe keeps the slot, because its own Cargo may be
  the one holding the lock.
- **A shared holder:** the probe keeps the slot, because the wait before leasing
  only waits for exclusive holders.

Wait, timeout and `oxide status` holder lines advise how to recover without
corrupting Cargo's cache: stop the named holder if it is your own stuck process,
never delete or edit `.package-cache`, avoid online `cargo update` or
`cargo fetch` while other builds share the cache (use `--offline` instead), or as
a last resort use a task-local `CARGO_HOME` (which avoids the wait at the cost
of re-downloading the registry).

Holders come from `lsof` and `ps`, reached only past a cheap gate: a
nonblocking exclusive attempt on a separate descriptor (which briefly holds the
lock when it succeeds). A process neither can name is reported as an
unknown holder, never guessed. Cargo acquires the cache exclusively, so a shared
holder stalls a waiter just as an exclusive one does, and the freshness probe
counts either mode as blocking; `oxide status` still reports only exclusive
holding. Oxide never creates the lock file. A holder's run time is the process's
age, not the time the lock was taken. An identified holder is listed first and
marked `holds it`; the others are waiting. If the holder cannot be identified and
the command itself holds the lock while another Cargo waits, the line can name that
waiter.

## Cargo home hygiene

The Cargo home is `CARGO_HOME`, or `$HOME/.cargo` when that is unset or empty.
Oxide reports it and offers one explicit cleanup request. It never deletes there
itself.

- `oxide status` prints the path, the [package-cache lock](#cargos-package-cache-lock)
  state, and says the path is not measured. `oxide status
  --measure` adds an allocation figure from one bounded walk that counts each inode
  once. Symlinks are not followed and mounts are not crossed. The walk shares the
  60-second measurement budget.
- `oxide clean --cargo-cache` takes no other argument. It runs one pass of Cargo's
  own automatic cleanup, with `cache.auto-clean-frequency="always"`, and with
  network refused. Oxide's loopback listener closes every connection, and the
  libcurl proxy variables are removed. It runs under Cargo 1.97.1 (`c980f4866`)
  and Cargo 1.100.0 (`3acc79c0c`), so it now runs inside Oxide's own pinned
  1.100.0 checkout as well, and continues to refuse unqualified Cargo releases.
  It refuses before Cargo runs when the environment or
  config could disable, redirect or fetch:
  - environment that disables cleanup, uses the Git CLI, or redirects registries,
    sources or unstable features;
  - config keys outside the contained set: sources, registries, credential
    providers, `include`, `patch`, `paths`, unstable settings, program wrappers and
    unknown keys. TOML 1.1 syntax is accepted; unreadable or unparseable config
    refuses too;
  - a missing or oversized `Cargo.lock`, or a lock with any source other than
    crates.io;
  - an offline `cargo metadata --locked` that fails, or a workspace not covered by
    the Oxide guidance block.
- Outcome: `ran`, `skipped` (Cargo's own reason, such as the frequency gate or a
  held cache lock) or `failed`. No freed-space claim is made.

## Measuring a cache-hit build

Run the same command twice from the same checkout without changing the source,
toolchain or build settings. Keep Cargo's progress output visible. For example,
run `oxide build --workspace --locked` twice. To measure an Effigy selector, run
that selector twice. A running test and `test --no-run` use different output
destinations and different slot keys.

Compare `slot <id>` in the two closing `oxide:` summary lines. After each run,
find that slot in `oxide status` and compare its most recent graph fingerprint.
`oxide status --json` gives the full fingerprint in the slot's first `graphs`
entry. The same slot and graph with no Cargo `Compiling` lines on the second
run shows Cargo reused its artifacts. `warm` means the slot already existed,
and `cache: kache` means the compiler wrapper was active. Those labels alone
are insufficient to establish an artifact hit.

Kache 2.5.0 keys integration tests that read `CARGO_BIN_EXE_<name>` at compile
time on that environment value. Changing the final test target directory can
therefore cause a compiler-cache miss. This repository's tests now resolve
companion binaries at run time, removing the explicit compile-time read. A
2026-12-14 comparison still missed `scratch_status` across two target slots;
`kache explain scratch_status` named `CARGO_BIN_EXE_oxide` as a differing
input, so the expected cross-slot hit remains unverified.

## Status and inspection

- `oxide status` is read-only. It takes no pool lock, reconciles nothing and walks
  no payload. It reports recorded facts: pool and slot membership, each slot's
  recorded directory and holder, waiting commands (noting waiters blocked only on
  a checkout or slot), clean marks, the selected pool and fallback reason, the
  configured mode, the latest use and each slot's last recorded size with its
  age. A slot marked for deletion shows as pending reconciliation, not as idle,
  and a ledger-idle slot whose Barge hold is still held by another process is
  reported as Barge-held (not reusable or evictable) when observable.
- Slots show their recent graph fingerprints, package or manifest selection,
  features, command class and last use. `oxide status --json` provides the
  recorded slot inventory as `oxide.status/1`, with `internal` and
  `removable` pool objects (`removable` is null when no registration is
  recorded). Each slot's `graphs` array is newest first. Entries include the
  full `fingerprint`, `packages`, `manifest`, feature flags, `class`,
  `targets`, `units`, `recipe`, `last_used_ms` (Unix milliseconds) and
  the pool-local `use_sequence`. An empty `targets` list means Cargo's
  implicit host target.
- `oxide status` names the storage limit of the selected pool. The config
  budget is labelled as the internal pool's; a selected removable pool shows
  the admission cap recorded at registration, and the internal pool as the
  fallback shows the budget. When the compiler cache is active it also shows
  the Kache store's size limit and its source: `[compiler_cache] max_size` from
  the config file when set (see [compiler cache size
  limit](#compiler-cache-size-limit)), `12GiB` for a Barge in-slot store,
  otherwise Kache's default (5% of the volume, between 5 GiB and 100 GiB). That
  line reads no store, runs no `kache` command and scans nothing.
  `status --json` adds a `compiler_cache` object with the same facts.
- `oxide status --measure` runs the bounded walks (the whole payload, each slot,
  the checkout's stray-output scan and the Cargo home) under one 60-second budget.
  It still writes nothing. A pending deletion makes coverage unknown.
- Recent maxima report the pool lock from `admission-cost.json` and the
  front-door admission lock from `admission-lock-cost.json`. Each line shows the
  slowest recent hold's breakdown and maximum operation counts. A crash can
  leave either history unreadable. The next sample starts it again.
- Recent long holds name the holder of each admission-lock hold of two seconds
  or more, from `admission-long-holds.json` (oxide#502). The process that held
  the lock writes one bounded record on release: its pid, subcommand name, the
  phase that held most of the hold (the non-wait phase with the most innermost
  time while it was held, counting an enclosing phase that was already open when
  the hold began and any nested phase that closed before the release), and the
  hold's duration. It also names the slowest single sync, rename or pool-lock
  wait in the hold and the kind of file it was for, such as `directory sync of
  control directory`. Those are fixed names, never a path (oxide#538). Status
  shows the longest. A holder still running when a waiter gives up is not yet
  named, because it records only when it releases.
- Status also reports the config file and its source, the effective host limit,
  Time Machine and Spotlight state, legacy and orphaned pools, the newest 16
  automatic recoveries, and the temporary-directory choice the next command would
  make.
- `oxide pool describe --json` prints schema `oxide.pool.describe/1`. It is the
  stable, read-only view other tools use to find the registered drive. It opens no
  pool and takes no lock. Consumers branch on `available` and not on reason strings.
  Fields:
  - `removable` is `null` when no drive is registered. `mount_point`, `volume_uuid`,
    `mode`, `reserve_bytes`, `pending_reconciliation_slots` and
    `pending_reconciliation_slot_ids` describe a registered one. `payload` and
    `outputs` are the registration's payload and outputs directories under the
    mount point, `null` when no registration can be read.
  - `available` is passive eligibility. It needs the mount to hold the registered
    volume's root, the UUID to match, the volume to be writable, the payload to
    exist, and the config and ledger to read cleanly: the kernel checks a build's
    selection makes, with no `diskutil` call. Free space is not part of
    `available`; the reserve is a prune trigger. `--verify-container` adds the
    `diskutil` APFS container and role recheck that registration makes; every
    `diskutil` or `plutil` call it makes is then bounded by one 5-second deadline
    for the child and its output. Host descheduling can delay the actual return.
  - `unavailable_reason` is `absent`, `identity_mismatch`, `volume_unusable`,
    `metadata_unknown`, `control_missing` or `payload_missing`, or `null` when
    available.
  - `suggested_scratch_root` is always outside `payload`. It is a suggestion, not a
    write grant.
  - Exit code is 0 whenever a description is produced. Before writing, a consumer
    must recheck the UUID, the mount root and that the device differs from both `/`
    and `/System/Volumes/Data`, and read free space against `reserve_bytes` only as
    a prune trigger, never as a refusal.

## Adoption: `oxide init` and `oxide new`

- `oxide init [cargo init args]` makes the directory a Cargo project if no manifest
  exists, running `cargo init` with the supplied arguments. With a manifest present,
  Cargo-only arguments refuse. `oxide new <path>` is `cargo new` followed by the same
  adoption step.
- Adoption writes or refreshes one marked block in the guidance root's `AGENTS.md`.
  The guidance root is the Git work-tree root when the project is inside Git, else
  the project itself. The block sits between the whole-line markers
  `<!-- oxide:begin -->` and `<!-- oxide:end -->`. It lists the covered Cargo
  workspaces in `<!-- oxide:workspaces: . crates/app -->`, sorted and unique.
  Re-running is idempotent. Text outside the markers is never touched. Malformed or
  duplicate markers, and uncertain Git answers, refuse with nothing written. A nested
  workspace's own `AGENTS.md` is never given a second block.
- `oxide init` adds `/.oxide-outputs/` to the workspace `.gitignore` if it is not
  already there. It does not rewrite other rules. It warns when a member link path
  is not covered by Git.
- Readiness output covers the workspace and guidance root, covered paths, the
  resolved toolchain, the pool a build would select and the configured pool (both
  not measured), and any Effigy routes that still call plain `cargo`. Effigy files
  are never edited.

## Switching an existing project

Standing rules for consumer projects, applied to every Rust project under Tom's
Dev directory:

- **Selectors.** Ordinary build, check, clippy, test, nextest and format routes call
  `oxide`. There are no per-selector `:cargo` siblings. The only escapes are
  machine-wide and explicit: Effigy's per-program fallback (`[programs.oxide]
  fallback = "cargo"` in `~/.effigy/config.toml`, installed with `force = false`, so
  it acts only when `oxide` is missing; set `force = true` while `oxide` is broken),
  `EFFIGY_OXIDE_ESCAPE=cargo`, or running `cargo` by hand. The fallback runs
  `cargo` with the same arguments. It does not cover `oxide exec` or Oxide-only flags.
- **CI.** CI selectors call `oxide` like local selectors. If an Effigy runner
  cannot provide `oxide`, use Effigy's machine-wide per-program fallback instead
  of adding a project-side `GITHUB_ACTIONS` switch.
- **Stays on Cargo:** CI and release workflows, container and VM builds without
  Oxide, product code that runs Cargo as part of its own behaviour, test fixtures,
  and scripts that set their own `CARGO_TARGET_DIR`. Oxide replaces that variable.
- **Tools that run Cargo themselves** (the Tauri CLI, packaging scripts) run under
  `oxide exec --`. A `CARGO_TARGET_DIR` set on the `oxide exec` call itself does not
  survive. Move it into the tool's own command, with `--target-dir`, or into its
  child environment.
- **Sibling binaries.** In integration tests that need cache reuse across
  slots, resolve companion binaries at run time: prefer `NEXTEST_BIN_EXE_<name>`,
  then `CARGO_BIN_EXE_<name>`, then the profile directory above the test
  executable. A compile-time `env!` embeds the output path in the test unit.
- **Throwaway stages.** A stage outside Git, or one whose `.gitignore` cannot
  cover the member links, is an unconverted checkout. It builds into a real local
  `target/`, prints one notice, and needs no preparation. Keep stages under the
  drive's `scratch/` or `OXIDE_TASK_SCRATCH_ROOT`.
- **Toolchain pins.** `cargo +<toolchain>` becomes `RUSTUP_TOOLCHAIN=<toolchain>
  oxide`, or a `rust-toolchain` file.

## Dogfooding in Oxide's repository

Oxide's own repository is the only adopter that installs the binary.

- **Installed binary.** `~/.local/bin/oxide` is a regular file built by
  `scripts/oxide-install.py` from a pinned commit on pushed `origin/main`. The pin
  is `--pin <commit>`, or `OXIDE_INSTALL_PIN`, or the tip of `origin/main`. The
  installer authenticates the pin with `git ls-remote` and a private ref. It builds
  from `git archive` in a private directory with
  `cargo build --release --locked --offline --bin oxide`, stamped with the pin and
  a fresh instance. Installs use a sibling temporary file and a no-clobber `link`.
  Every directory on the path must be owned by this user, and none may be a link or
  writable by others below `HOME`.
- **Receipts.** Each install writes an owner-only JSON receipt (version 2) under
  `~/.local/state/oxide/install/`. It records the pin, tree, toolchain, build
  command, path, size, time, SHA-256, build instance, and the build's
  `control_state_version` and `registration_version`, read by an effect-free probe.
  A build that cannot report them is refused before anything is installed.
- **Initial install** (internal task `effigy oxide:install`) refuses if any `oxide` is on `PATH`
  or the destination exists.
- **Reinstall** (internal task `effigy oxide:reinstall`, the `--replace` mode) replaces only a
  regular, user-owned binary whose hash matches the newest receipt. It saves that
  binary beside its receipt as `<receipt>.binary`, mode `0700`, verified by hash.
  Swaps are serialised under the install lock. The destination is rechecked
  immediately before the atomic rename, and the old inode is kept until the new
  receipt is published.
- **Canary** (internal task `effigy oxide:canary -- --pin <commit>`) runs before a storage-affecting
  pin is installed, after reviewed merge. It stages the same build, runs `status` and
  `pool describe --json`, then in a fresh dependency-free crate on the selected
  pool's scratch directory runs two offline `oxide check`s. The first creates
  a slot and the second must reuse it. The new slot has a 10-second limit for
  each of its admission work and longest admission-lock hold. Warm reuse has a
  5-second limit for each. Override them with `--new-seconds` and
  `--warm-seconds`. The measurement ends when the child starts. Each check has a 300-second
  admission budget and a 60-second execution budget. The receipt records
  FAIL before the attempt, and PASS only after both checks and cleanup. The crate is
  removed only after writer closure is confirmed.
- **Canary figures:** wall time, queue wait, lock wait, other wait and
  "admission excluding queue wait" are observations. The two limits use the
  pre-child [phase timing](#phase-timing) split. The longest admission-lock hold
  is the time the staged check itself held the lock, not the wait for it. A pin that predates split
  timing uses the earlier elapsed-minus-queue limit.
- **Canary modes** (oxide#323). All modes share one receipt per pin:
  - *Live* (default): as above. It refuses when any staged capability differs
    from the installed receipt's: `control_state_version`,
    `registration_version`, `ledger_version` and `writer_generation`.
  - *`--scratch-root DIR`*: a fresh pool under `DIR`, created at an explicit path
    with `OXIDE_POOL_CREATE=1`. No live pool is read or written and no live-version
    check applies.
  - *`--format-change`* (optionally with `--scratch-root DIR`): for a build that
    changes the persisted format. Oxide reads the live `config.json`, `ledger.json`
    and `oxide-managed/state.json` read-only and copies them into a scratch pool
    layout. The copy always lives on the internal pool's volume (`DIR`, or the
    pool's sibling `scratch/` by default), never on a registered removable
    volume's scratch directory, because an explicit internal pool on an external
    volume is refused. The copy carries an empty owner-only `payload/slots/`
    directory (a payload with no `slots/` refuses as unknown accounting before
    the copied ledger is read); the staged binary initializes the copy's own
    Barge state under the copied `oxide-managed/` directory on first open and
    reconciles the copied ledger there, so the live pool is never written. The
    staged binary then runs status, a new-slot check (which
    performs the upgrade) and a warm rerun, all against the copy. It prints the
    control-state version before and after the upgrade and refuses if the upgraded
    version is not the staged one, if the live state is newer than the staged build,
    or if any live document's bytes or file identity changed during the run. Its PASS
    satisfies `--require-canary` for the pin.
- **Required canary.** `--require-canary` on install or reinstall requires a PASS
  receipt for the same pin, less than one hour old. It is checked before the build
  and again under the install lock before the swap.
- **Rollback** (internal task `effigy oxide:rollback`) restores the prior binary named by the
  newest receipt. It verifies every hash, builds nothing, and writes an owner-only
  rollback receipt. Format differences then follow
  [persisted state](#persisted-state-versions-and-downgrade).
- **Process report.** After the swap, the installer lists same-user `oxide` processes
  it observed before the swap, with PID, start time and command line. It sends no
  signals. It is a point-in-time report, not proof of writer closure.
- **Preflight.** `--check` stops after the preflight and builds nothing.
- An update that adds a forward-only state fence needs no older-generation writer
  running. The planner confirms that no milestone or project QA run is active before
  installing. Atomic replacement leaves an already-running process on its old inode.
  Old commands can still refuse newer state.

## Installed-binary hand-off

A command whose `oxide` is older than the control state it finds hands off once to
the installed binary, instead of refusing:

- **Trigger:** before any store is opened, the front door reads at most three control
  documents, read-only: the internal `state.json`, and the removable pool's
  `removable/state.json` and `removable.json`. A numeric `version` above this
  binary's own triggers the hand-off. Missing, unreadable, oversized or malformed
  documents trigger nothing. Plain passthrough, usage-only `exec` and the launch
  probe skip the check.
- **Candidate:** exactly one executable, the newest install receipt's path, opened
  without following links, verified against the receipt's size and SHA-256, owned
  by this user, executable, not group- or world-writable, and reached through
  `PATH`. No other executable is searched or installed.
- **Hand-off:** prints one notice, `oxide: handing off to the installed binary (state is newer than this one).`,
  then executes the candidate with the caller's arguments and environment, adding
  `OXIDE_INTERNAL_HANDED_OFF=1`. That marker prevents a second hand-off. Signals and
  exit codes are the executed binary's.
- **Refusals:** any mismatch, or a missing candidate, prints
  `oxide: oxide was upgraded during this command; re-run.` and exits 75. Cargo's own
  exit 75 is passed through untouched.
- **Residual:** the executed file is checked, not bound. A same-user rename between
  the check and `exec` can substitute the inode.

## Persisted state versions and downgrade

- **Writer generation.** The control document carries `minimum_writer_generation`
  (control schema 10). The first mutating open publishes the binary's generation.
  Admission, registry publication and removable registration recheck it after
  taking their lock. A stale writer exits 76 with
  `oxide was updated while this command waited; rerun it`. Advance the generation
  only when an update must exclude older writers.
- **Format versions.** Bump the owning version for any change to persisted ledger,
  control, registry, unit activity or receipt layouts, including optional fields. Either show that
  the previous reader can read the new bytes, or document the downgrade. The
  ledger writes version 2 and still accepts version 1. Install receipts are version 2.
- **Downgrade.** Before resuming an older writer or format, the planner positively
  closes Oxide writers and pauses launches. It covers the internal pool, any
  registered removable pool's control files, and any other pool the newer binary
  touched. Keep owner-only copies of the control and ledger documents before editing.
  Preserve every lease, slot, output link, Barge root and pin. Settle any
  `held-eviction.json` with the current writer first. Convert only a documented pair,
  one file at a time, through an owner-only sibling and an atomic rename. For any
  other pair, stop.
- **Output receipt version 4.** Older binaries refuse these per-checkout
  receipts. Keep a version-4-capable binary for checkouts whose receipts were
  written in version 4. There is no version 4 to version 3 conversion because
  the older format cannot preserve checkout identity and its root namespace.
- **Unit activity downgrade to version 1.** Include owner-only backups of
  the unit activity records in the paused downgrade. In each affected pool,
  convert version 2, 3 or 4 records in `oxide-managed/units/` by setting
  `version` to 1 and removing the top-level `cursor`, `tracking_since_ms` and
  `closeout_sequence` and each unit's `identity` and `seen_build`. Preserve the
  slot identifiers and the age timestamps `updated_ms`, `last_active_ms`
  and `observed_mtime_ms`. After
  atomically replacing each record, remove its matching `.complete` stamp
  so the older writer performs a full walk. The timestamps preserve prior
  reads whose filesystem access times were reset during arming.

## Validation

Oxide follows the lean validation policy ([vision](../vision.md#validation-policy)):
ordinary tests, plus one independent review of the exact published head. No native
proof ladders, reviewer-native sessions or qualification selectors exist.

- Each product brief names its covering selectors, a wall-clock limit and a
  scratch-disk budget.
- The author runs `rust:compile`, `rust:compile-release` (with `-D warnings`),
  `rust:format` (`rust:format-write` while authoring), `docs:check` when docs
  change, and the covering unit and integration suite, `rust:barge-adoption`.
- `rust:barge-adoption` requires `cargo-nextest` and runs up to eight tests in
  parallel, each in a separate process. This isolates process-wide environment,
  umask and signal changes as well as fixtures keyed by process ID. One private
  per-run directory under the invoking `TMPDIR` is passed as `TMPDIR`, `TMP`,
  `TEMP` and the fixture roots. It is removed only after success. A failed run keeps it. Effigy
  owns the heavy-admission and 600-second deadline. Unit tests inject only the
  platform inputs that otherwise need boot-volume paths. Their file operations stay
  in the private fixture. Crash recovery, deletion and removable-media behaviour are
  covered by ordinary regression tests.
- Linux: `rust:barge-adoption-linux` compiles all targets offline for the installed
  target, including the Linux pool regression. It makes no link or runtime claim.
  The CI `check-linux` job also runs the session-broker unit tests and the
  nested-session CLI tests on Linux, in an owner-only scratch directory. The rest
  of the suite stays macOS-only.
- Other surviving selectors: `rust:tree-duplicates`, `dogfood:scripts:test` (the
  installer's synthetic install, rollback and canary cases, including the three canary
  modes with a fake staged binary and a check that the format-change run never names
  or writes the live documents).
- The independent reviewer judges the exact head, its regressions and the author's
  evidence. The reviewer does not repeat the covering selectors and reports missing
  evidence.
- Resource figures are observations, not acceptance thresholds. Do not run full
  `effigy qa`, or repeat completed validation, without a changed input or an open
  finding.
- Installing a storage-affecting binary is a separate planner step after merge. See
  [dogfooding](#dogfooding-in-oxides-repository).

## Changelog and release

- Each pull request adds one fragment, `changelog.d/<task-or-PR>-<slug>.<type>.md`,
  where the type is `added`, `changed`, `fixed`, `removed` or `security`. The
  `[Unreleased]` section of `CHANGELOG.md` stays empty.
- `effigy changelog:check` runs inside `docs:check`. The internal
  `effigy changelog:test` task covers the checker. The internal
  `effigy changelog:fold --version <x.y.z> [--date YYYY-MM-DD]` task folds
  fragments only during release preparation, under explicit release authority.
- Release, tags and publication are governed by the [release contract](release.md).

## Not implemented

These are not current behaviour. Their designs are proposed only.

- `linux-image-v1` storage, CI cache save and restore, and container
  executors. Linux has no runtime proof of storage behaviour yet.
- A per-project default platform in Oxide, or running Oxide itself on a machine.
  Effigy's selector `platform` field supplies a selector default.
- Alternative run strategies, such as ahead-of-time or JIT codegen or hot patching.
- Per-project profile overrides or project files. Oxide reads none.
- Interception of plain `cargo`, and an adaptive `rustc` wrapper for builds that
  bypass Oxide.
