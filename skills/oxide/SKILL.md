---
name: oxide
description: Build, test and run Rust through Oxide. Use in any Rust project whose AGENTS.md carries the Oxide block, or when the user mentions oxide. Covers the command rule, profiles, the reported strategy, waits and refusals, oxide status, and oxide clean versus cargo clean.
---

# Oxide

Oxide is Cargo with managed build storage, profiles and execution.

## The rule

Write `oxide` wherever you would write `cargo`. Arguments are Cargo's.

```sh
oxide check
oxide test -p core -- --nocapture
oxide run -- --port 8080
oxide add serde        # non-building commands are plain Cargo
oxide deny check       # deny/audit/outdated/machete forward unchanged, no lease
oxide nextest run      # other external subcommands are leased
oxide exec -- npm run tauri build   # a tool that runs Cargo itself
```

`oxide exec [--manifest-path <Cargo.toml>] [--profile quick|debug|release] [--output <member>]… -- <command…>`
runs one tool that calls Cargo for one workspace with Oxide's storage, recipe
and wrapper policy. Oxide's options go before `--`; the command after it is
kept exactly and keeps your working directory. `--profile` picks the recipe
only: the tool still chooses dev or release itself. Outputs stay in
`<workspace>/target`. The slot stays held until every process in the tool's
group exits. A terminal stdin is not passed (the tool reads end-of-file).
Cooperative only: a tool that sets its own `CARGO_TARGET_DIR`, switches
workspace or toolchain, or daemonizes escapes Oxide.

A checkout whose outputs Oxide places at profile members (`target/debug`,
`target/release`, `target/<triple>/debug`, `target/<triple>/release`) uses those
members for `oxide exec` and for external subcommands such as `oxide nextest` or
`oxide llvm-cov`: their member set is derived from the checkout's committed
placement (the receipt), so they run without `--output` and without guessing a
profile. Declare the set explicitly only to place a member the checkout does not
already place (a custom profile directory or a triple it has never built),
repeatable: `oxide exec --output debug -- npm run tauri build`. A tool that
passes its own `--target` needs the matching `<triple>/debug` or
`<triple>/release` declaration in that project's selector. A tool's own
directory that is not a profile member — `target/doc`, or `target/nextest` for
nextest — stays a real local directory and is not placed; in a profile-layout
checkout Oxide reports it once, by name, in its `tool directories kept local`
line, and never walks it. Other layouts (never converted, ephemeral,
whole-target, detached) print no such line. A member
the receipt records as a real directory is kept local and reported once in its
own unplaced-member line. First conversion uses profile layout by default; `oxide outputs adopt` also selects
it explicitly. `oxide outputs detach` returns the checkout to real directories.
Existing whole-target links remain until explicitly detached and adopted.

Plain `cargo` still works but builds privately and wastes space;
`oxide status` reports that output.

## Profiles

- `quick` (default): line tables, fastest feedback.
- `--profile debug`: full debug info, for a debugger session.
- `--release` or `--profile release`: the project's own release profile.

`quick` and `debug` tune Cargo's `dev` profile, so binaries land in
`target/debug/` as with plain Cargo; the latest build wins.
External tools get the quick recipe with no flag: `oxide nextest run`.
A tool's `--cargo-profile debug` selects Cargo's own profile.
`--no-dep-debug` opts quick builds into reduced dependency debug info.

## Version

`oxide --version` (or `-V`) prints this build's package identity, its source
pin — ``unknown`` for a build the installer did not stamp — and whether it is
the installer's verified binary (with the receipt's digest kept separate from
the binary's), then Cargo's own version. `oxide --list` passes straight to
Cargo.

## What Oxide prints

After each building command, Oxide prints a short, visually separated summary on stderr:
`oxide: quick · slot 3 warm · 4.2s · cache: kache` (plus `oxide: outputs: …` when outputs went outside `target/`, and any warnings, refusals or actionable notices).
Colour is enabled when stderr is a terminal, or forced with `CLICOLOR_FORCE=1` or `CARGO_TERM_COLOR=always`, and disabled by `NO_COLOR` or `CARGO_TERM_COLOR=never`.
Set `OXIDE_VERBOSE=1` for internal detail (strategy, slot size, soft budget, pool backend and path, full cache paths, temp source, flush timings and pool-lock hold diagnostics).
In verbose mode, the strategy is how Oxide met the profile: `build+execute` for Cargo `run`,
`test` and `bench`, `exec`, and recognized execution subcommands of `nextest`,
`llvm-cov` (including its default) and `miri`; `build` for known compilation
and reporting commands; `tool` when Oxide cannot classify an external tool
invocation. Cold means the slot was rebuilt; that is normal after `oxide clean`.
A new worktree of the same repository usually starts warm on another
checkout's idle slot: Oxide adds a notice with what the freshness gate refreshed and
that inputs outside Git or ignored by it are not checked. If
Oxide says the gate refused a slot, it builds cold. Kache shares compiler
results across worktrees when available. Set `[compiler_cache] mode = "off"` or
`OXIDE_COMPILER_CACHE=off` to disable it; `auto` is the default. Barge in-slot
commands use Barge's shared cache. Set `OXIDE_TIMING=1` for preparation timing.

If admission waited, Oxide prints `oxide: waited …; slot ready` after the
final freshness gate and cancellation check, before spawning Cargo or a tool.
The summary adds the cumulative monotonic wait duration across reacquisitions.
The existing elapsed value keeps its whole-invocation meaning, including
freshness-gate and execution work. The measured wait is attributed to the last
observed exclusive reason (queue, host limit, checkout, clean, project cap,
uncertain slot or capacity); polling and admission work after that observation
stays with the category. These reasons are observations, not root causes, and
do not include Cargo-lock, Cargo or execution time. If checked monotonic timing
fails, Oxide reports that the wait duration is unavailable.

## Time budgets

Leased commands take opt-in budgets: `--admission-budget` bounds everything
before the build or tool starts (preparation, slot waits, freshness) and
`--execution-budget` bounds compilation, Cargo locks, tests and closeout from
the observed start. Either may be given alone; an omitted axis is unbounded.

```bash
oxide test --execution-budget 90s          # stop a hung test run
oxide check --admission-budget 45s         # give up before starting Cargo
oxide run --execution-budget 120s          # one window through build + program
oxide exec --execution-budget 300s -- npm run tauri build
```

`dur` is milliseconds or seconds (`30s`, `1500ms`), at most seven days.
An admission expiry starts nothing and exits 124; an execution expiry stops
the command's own process group and exits 125. A child that exits 124 or 125
on its own is still that child's exit, not a budget stop. `run` with an
execution budget holds the slot until the program exits, so `oxide clean` and
another command in the checkout wait for it. Use `--budget-events <fd>` with
a nonblocking pipe for typed JSON records (start phase, late start, terminal
outcome); a lost stream makes the run unknown, never a typed success. Budgets
do not cover kernel-blocking operations, a `setsid` escapee, or sleep time on
macOS. Nested `oxide` calls on macOS and Linux inherit the tighter outer
execution deadline through the session broker.

## Platform runs

`oxide check`, `clippy`, `test` and `nextest run` take
`--platform <os-arch|os-any|any>` to verify on a machine
Barge knows, for example `--platform linux-x86_64`. A matching host runs as
usual. A remote run sends the working tree (not ignored files), streams output
and ends with `oxide: <profile> · remote …`. `oxide exec --platform <constraint> -- cargo`
can place the same verification commands. Other wrapped tools stay local.
Remote `exec` gets the verification environment allowlist, so a wrapper's
`CARGO_TARGET_DIR` stays here. Commands that need their outputs here refuse
the flag outside `exec`.
`--run-result <path>` (or `OXIDE_RUN_RESULT`) writes the result JSON for review
evidence.

Remote exit codes are the command's own, plus 124 and 125 for the budgets and
130 for a cancel. Exit 75 with a `failed at …` line means the machine failed
and this host cannot stand in. Exit 76 means the result is unknown: check
`barge run status` and do not blindly repeat the command. Do not drop
`--platform` to get past a refusal; report it. Refusals include a submodule
that is uninitialised, dirty or not at its recorded commit, Git LFS, and any
absolute or outside-the-checkout path in arguments or flags such as `RUSTFLAGS`.

## Waits and refusals

- `oxide: waiting for …` reports the current observed admission reason. A
  command prints a changed reason up to eight times, then one notice that
  further changes are omitted; queue-position changes alone do not print
  another reason line. The reason categories and measured durations are
  approximate observations of waiting state, not simultaneous root causes.
  A second command in a busy
  checkout normally takes another slot instead of waiting. Let it wait; do not kill it or fall back to `cargo`. Ctrl-C cancels a wait
  (exit 130).
- Oxide places build output, so it refuses `--target-dir`, a leading
  `+toolchain`, `--config` keys for `build.build-dir` / `build.target-dir`, and
  `--config` file paths. Drop the flag; do not work around it.
- Exit codes are Cargo's, or the program's for `oxide run` and `oxide exec`
  (127: program not found). Exit 75 with
  `oxide: oxide was upgraded during this command; re-run.` means this `oxide`
  is older than the pool's state and could not prove the installed binary
  understands it. Run the command again from a shell that resolves the new
  `oxide`; do not retry in a loop, delete state or fall back to plain `cargo`
  for a slot build.
- `oxide: handing off to the installed binary (state is newer than this one).`
  means this `oxide` was older than the pool's state, so the command was
  re-run once as the installed binary with the same arguments. That is normal
  after an upgrade; the next command starts on the new binary.
- `oxide: reserve stop: …` on a directory pool means host free space fell
  below about 22 GiB, so Oxide stopped the build to protect the 20 GiB
  reserve. Free disk space before retrying; do not loop. If it says closure
  is unconfirmed, the slot stays held until those processes exit.

## Status and cleaning

- `oxide status` is fast and read-only by default. It reports recorded facts
  only: pool and slot membership, each slot's recorded directory, holders,
  waiting commands, clean marks, flushes, the registered drive mode and latest
  use. A slot size is a recorded observation from an earlier acquiring
  command, shown with its age, source and lease, or `not measured`; it may have
  changed since, and recorded sizes are never a current pool total. It takes
  no pool lock, creates no lock, reconciles and deletes nothing, walks no
  payload, checkout or Cargo home, and runs no Cargo, `tmutil` or `diskutil`.
  A slot recorded as being deleted shows as a pending reconciliation, not as
  idle. Cargo-home and stray-output lines say not measured.
- `oxide status --measure` runs the bounded whole-payload walk, each slot's own
  walk, the checkout stray-output scan and the Cargo home once, under one
  cumulative 60 s budget, and reports current bytes and coverage. It still takes
  no pool lock, reconciles and writes nothing, and does not refresh the
  recorded sizes; a recorded deletion stays pending and makes coverage unknown.
- Each recorded lease-ticket PID comes with an approximate age from the
  owner-private ticket file's creation time (or modification time if creation
  time is unavailable). Missing, symlinked, foreign, unreadable or future
  timestamps remain unknown. The lookup reads metadata without opening or
  mutating the ticket; wall-clock jumps cannot all be detected, and age never
  affects admission or recovery. A ticket can be stale, so its PID and age do
  not prove that a command is still alive. Clean commands waiting for the
  checkout barrier have no ticket yet and are not listed. Ticket age is a
  wall-clock file age, not the measured monotonic wait.
  `oxide status` never creates the pool.
- `oxide pool describe --json` (macOS): the registered drive as stable JSON
  (schema `oxide.pool.describe/1`). Branch on `available`, not on reason
  strings. It reports the registered mode even when the volume is unavailable.
  It changes nothing. The answer is a snapshot: before writing into
  `suggested_scratch_root`, recheck the volume UUID, the mount root, that the
  device differs from both `/` and `/System/Volumes/Data`, and free space above
  `reserve_bytes`. The suggestion is not write permission, and nothing writes
  under `payload`. The full contract is in `docs/knowledge/contracts/workflow.md`,
  section `oxide pool describe --json`.
- A registered removable drive has `ephemeral` or `permanent` mode. Register
  one with `oxide pool register-removable <mount> --reserve <size> --cap
  <size> [--mode ephemeral|permanent]`; the default is `ephemeral`. Change an
  existing registration with `oxide pool set-mode <ephemeral|permanent>`.
  The setting can be changed while the drive is absent. Both modes use the
  same availability checks and pool preference: `ephemeral` keeps final outputs
  in `<workspace>/target`, while `permanent` places them on the drive. A slot
  lost with an unplugged drive stays held or quarantined:
  `oxide pool recover-interrupted <slot>` releases an interrupted one, while
  legacy quarantined generations without cooperative Barge hold history remain
  retained.
- If a permanent drive cannot be used, Oxide warns before admission with the
  actual fallback reason, then includes that reason in the command summary
  when one is produced. Ephemeral mode keeps the existing fallback line.
  `oxide status` shows configured mode separately from the pool selected for
  the next build, including its fallback reason.
- In permanent mode `<workspace>/target` stays a real directory and Oxide owns
  profile-member links (`debug`, `release`, `<triple>/debug`,
  `<triple>/release`) into the drive's output root, after a fresh checkout's
  first build when it is not already on the drive's volume, or an explicit
  `oxide outputs adopt`. A checkout already on the drive stays unconverted and
  gets the existing one-line warning on each build; explicit adoption remains
  available. If volume identity is unknown, automatic conversion still proceeds.
  Legacy whole-target checkouts (where `target` itself is a link) switch to the
  profile layout via `oxide outputs detach` followed by `oxide outputs adopt`.
  To keep one checkout's outputs in place, run `oxide outputs detach` in that
  checkout: it restores a real empty `target`, keeps every output root and its
  bytes, and records the checkout as detached. Detach works in either mode. A
  detached checkout stays unconverted automatically; the next builds use its
  real `target`. Before its first build, create a real empty
  `<workspace>/target` directory to opt that checkout out. Oxide never converts
  an existing real `target` automatically. `oxide outputs adopt` converts a
  missing or empty real `target` (or a detached checkout), and converts empty
  real member directories; a nonempty real `target` or nonempty real member
  refuses and is kept.
- A first conversion (`oxide outputs adopt`, or the automatic one on a fresh
  checkout's first build in permanent mode when it is not known to be on the
  drive) publishes owned `<workspace>/target/<member>` links only when Git
  ignores each exact repository-relative path. `/target`, `target`, and the
  directory-only `target/`, `/target/` or `**/target/` all cover the links; a nested
  workspace needs its exact repository-relative spelling, for example
  `/rust/target`. A tracked member, an unignored or re-included path, or a Git
  decision Oxide cannot confirm (no repository, no `git`, a timeout, an error
  or a bad answer) leaves an explicit `oxide outputs adopt` refusing with
  nothing changed. On the automatic conversion the same answer is
  ineligibility, not a failure: that build keeps its real local `target/`,
  stays unconverted and prints one notice, so a throwaway stage outside Git
  needs no preparation. `oxide init` warns with the rule that covers the
  member links. It appends `/.oxide-outputs/` to `.gitignore` when needed,
  leaves other rules alone and never adds `target/` rules. Already-created links,
  `detach`, `status`, `plan` and ordinary builds are unaffected.
- A root whose checkout is gone is never cleaned automatically. Inspect it
  with `oxide outputs prune --dry-run`, which prints a bounded preview and its
  SHA-256 and changes nothing; a real run needs those exact bytes
  (`--plan FILE --plan-sha256 HEX`), and Barge rechecks holds and pins before
  moving a root to marker-checked trash. Unknown legacy roots are retained, and
  a historical registry with non-empty `intents` or `cancelled_overflow`
  refuses safely instead of mutating roots. If any planned root is kept by
  Barge or its trash copy could not be deleted (so it frees no space),
  `--plan` exits 1 with a count of roots not freed; otherwise it exits 0. Never
  prune by hand or delete an `oxide-outputs` directory.
- A build that needs a new owned root reserves its nonce first; a
  `cancelled or replaced` refusal means another command or
  `oxide outputs cancel-reservation` changed that reservation: run the command
  again.
- On a pool converted before the version-2 registry, a build's relink refuses
  until `oxide outputs adopt` or `oxide outputs detach` upgrades the format;
  that upgrade waits for no other Oxide command to run in either pool.
- Old version 1 registrations without a mode read as ephemeral and remain
  unchanged until an explicit mode update. An update writes version 2 with a
  required mode. Older Oxide binaries refuse version 2; reinstalling a binary
  does not restore registration metadata.
- `oxide clean --cargo-cache` asks Cargo to clean its own download cache once,
  with network refused. Use it when the Cargo home is large and builds always
  run offline. It reads Cargo config and refuses (naming the key or file) for
  source replacement, registries, credential providers, `git-fetch-with-cli`,
  includes, unknown keys or unparseable files, and for git or custom sources,
  a missing `Cargo.lock` and similar routes; it reports `ran`,
  `skipped` or `failed`. Do not delete files in the Cargo home or a slot by
  hand.
- Oxide finds its config, pool and Builds drive from your account's home
  directory, not `HOME`, so a temporary `HOME` still uses the shared pool
  (with a one-line notice). `OXIDE_POOL` selects another pool and
  `OXIDE_CONFIG` another config file; `status` still reads the account's own
  records.
- `OXIDE_POOL_CAP` sets the cap only when a pool is first created.
- A leased command's children put temporary files on the selected pool: an
  inherited `TMPDIR` is kept, as its canonical path, when it is a writable
  directory on the pool's device, and otherwise Oxide owns one short
  directory inside the held slot and removes it at release; a `run` program
  that uses one keeps the lease until it exits, so a competing command cannot
  delete its temporary files. With `OXIDE_VERBOSE=1`, the summary says
  `temp: inherited <path>` or `temp: oxide <path>`. Oxide never writes to or
  cleans an inherited directory; `TMPDIR`, `TMP` and `TEMP` are all set to
  the chosen value for children only, and a command that can provide neither
  refuses instead of running on the machine default.
- Use `oxide clean`, never plain `cargo clean`. `oxide clean` waits for active
  commands in this checkout, removes its private output and slot affinity, and
  leaves shared slots intact. If `target/` holds anything Cargo did not
  create, it refuses and names it: move it out, or pass `--include-foreign`.
  `oxide clean --dry-run` prints every path a clean would remove. Plain `cargo clean` does not know the slot; with
  Oxide's storage environment it would delete the shared build directory.

## Adoption

`oxide init` (or `oxide new <path>`) makes a Cargo project if needed and
writes a short guidance block into `AGENTS.md`: the Git work-tree root's when
the project is inside Git, listing the Cargo workspaces it covers, else the
project's own. Re-running is safe. It prints readiness, including Effigy selectors that still call plain
`cargo`. A `:cargo` task or a `-cargo` test suite that calls plain `cargo` is
acknowledged once per run as an intentional escape; any other selector that
calls plain `cargo` is an actionable warning. It never edits Effigy files and
remembers nothing; switching a selector to `oxide` is the project's choice.

When switching selectors:
- **Escapes:** none per project, and no `:cargo` sibling beside each main selector. The only escapes are machine-wide and explicit: Effigy's `[programs.oxide] fallback = "cargo"` in `~/.effigy/config.toml` (installed with `force = false`, so it acts only when `oxide` is missing; `force = true` while `oxide` is broken) or `EFFIGY_OXIDE_ESCAPE=cargo`.
- **Stay on `cargo`:**
  - scripts that set their own `CARGO_TARGET_DIR`, because Oxide replaces it;
  - tools that run Cargo themselves, such as the Tauri CLI, unless run through `oxide exec` and checked in that project;
  - container builds;
  - integration tests that need sibling binaries and must remain safe across target directories. Resolve them at run time, preferring `NEXTEST_BIN_EXE_<name>`, then `CARGO_BIN_EXE_<name>`, then the profile directory above `current_exe()`. A compile-time `env!` embeds a slot-specific path in the test unit.

  Full rules: [workflow](../../docs/knowledge/contracts/workflow.md#switching-an-existing-project).
