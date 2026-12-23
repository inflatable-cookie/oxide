# Commands

`oxide` takes Cargo's commands and arguments unchanged, and adds its own storage, profiles and execution around them. Run `oxide --help` for the short usage summary. This page explains what each class of command does.

## Command classes

| Class | Commands | What happens |
| --- | --- | --- |
| Modelled | `check`, `test`, `clippy`, `build`, `run` | Profile-aware and leased. Oxide picks a compatible slot and sets the build directory for you. |
| Building passthrough | `doc`, `bench`, `rustc`, `rustdoc`, `fix`, and any unknown subcommand such as `nextest` or `llvm-cov` | Runs Cargo under a lease with Oxide's profile recipe. |
| Plain passthrough | `fmt`, `tree`, `metadata`, `add`, `remove`, `update`, `fetch`, `package`, `publish`, `install` and similar | Runs plain Cargo with no lease. |
| Exact passthrough | `deny`, `audit`, `outdated`, `machete` | Replaces itself with your Cargo, with the same arguments, directory, environment and exit status. |
| Extended | `init`, `new`, `clean` | Cargo's behaviour plus Oxide's step. See [getting started](getting-started.md) and [clean](#oxide-clean). |
| Oxide-owned | `exec`, `status`, `pool`, `outputs`, `targets` | Oxide's own commands, described below. |

Two rules apply everywhere:

- `--release` means `--profile release`. `--profile quick|debug|release` is Oxide's and is consumed by Oxide. Cargo's own `--cargo-profile` passes through to Cargo.
- `oxide <command> --help` runs `cargo <command> --help` and touches no storage.

Oxide refuses these before doing anything, because it places build output itself:

- `--target-dir`, and `--config` keys `build.build-dir` or `build.target-dir`
- `--config` file paths
- a leading `+toolchain`. Use `RUSTUP_TOOLCHAIN=<toolchain> oxide ...` or a `rust-toolchain` file instead.

## Profiles

| Profile | Use it for | Recipe |
| --- | --- | --- |
| `quick` (default) | Fastest feedback | Line-table debug info for every unit. |
| `debug` | Stepping through code in a debugger | Full debug info for every unit, including build scripts. |
| `release` | Production builds | Your project's own `release` profile. |

`quick` and `debug` set Cargo's `dev` profile through environment variables. Builds publish to `target/debug/`. Local leased `test` and `nextest run` keep the binaries they run in their slot, and `--no-run` publishes to the checkout. A `test` right after a plain `build` or `check` reuses that slot's compiled dependencies. `bench` keeps Cargo's release-based default unless you select a quick or debug recipe explicitly.

Use `oxide build --no-dep-debug` to keep workspace file and line numbers while omitting dependency debug information. Dependency frames can still appear, but may lose source locations. The flag works on `quick` leased Cargo commands. External Cargo subcommands need to accept and apply Cargo's `--config` option. `--profile debug`, `--profile release`, `--release` and `oxide exec` refuse the flag. The opt-in has its own build slots and still writes final outputs to `target/debug/`.

## Time budgets

Leased commands accept two optional limits:

```sh
oxide test --execution-budget 90s
oxide check --admission-budget 45s --execution-budget 300s
oxide run --execution-budget 120s
```

- `--admission-budget` covers everything before the build starts, including setup, slot and permit waits, and the freshness check. If it expires, nothing starts and Oxide exits with **124**.
- `--execution-budget` starts when the build process is seen to start. It covers compilation, tests and cleanup. If it expires, Oxide stops the process group (TERM, a short grace period, then KILL) and exits with **125**.
- A `run` keeps one window across the build and the program.
- Durations are whole seconds or milliseconds, such as `30s` or `1500ms`. Minutes and hours are refused.
- `--budget-events <fd>` writes one JSON record per line to an already-open, non-blocking pipe. If the pipe is lost, the run is reported as unknown rather than successful.

An omitted budget is unlimited unless a nested call inherits a deadline. On
macOS and Linux, a leased `oxide` call inside another leased command shares the
outer host build permit and gets its own slot. Its admission and execution each
use the tighter of their own budget and the outer execution time left. Help,
passthrough and inspection commands do not join.

## Cross builds

```sh
oxide targets --json
oxide build --release --target aarch64-unknown-linux-gnu --glibc 2.35
```

- `--target` builds into `target/<triple>/<profile>`, as with Cargo.
- `--glibc <x.y>` builds a `*-linux-gnu` target with that glibc floor, through [cargo-zigbuild](https://github.com/rust-cross/cargo-zigbuild) and [zig](https://ziglang.org/). It works on `build` only.
- Before taking a slot, `oxide build --target` checks that the toolchain this directory uses has the target, and with `--glibc` that zig and cargo-zigbuild are present. A refusal names the fix, such as `rustup target add --toolchain <name> <triple>`. Oxide installs nothing.
- Each glibc floor and tool version has its own build slot and compiler cache entries, so its first build is cold.
- `oxide exec -- cargo zigbuild` and `oxide zigbuild` partition the compiler cache by explicit GNU targets with floors. If targets are implicit, lack a floor, or arguments are ambiguous or unrecognized, Oxide bypasses the compiler cache.
- `oxide targets --json` reports the toolchain, its installed targets and whether `--glibc` is available. Inside a Barge slot it also creates and probes the recipe's caches. The shape is in the [workflow contract](knowledge/contracts/workflow.md#oxide-targets---json).

## Platform runs

`build`, `check`, `clippy`, `test` and `nextest run` can run on another platform or machine through [Barge](https://github.com/inflatable-cookie/barge).

```sh
oxide check --workspace --platform linux-x86_64
oxide test --platform linux-any
oxide exec --platform linux-any -- cargo nextest run --workspace
oxide test --platform any --run-result result.json
oxide build --release --bin effigy --target aarch64-unknown-linux-gnu --glibc 2.35 \
  --platform linux+label=cross-aarch64-gnu
```

- Platform constraints include `os-arch` (`linux-x86_64`, `darwin-arm64`),
  `os-any` (`linux-any`), `any-arch`, `any`, host forms, `local`, and bare
  architectures: `arm64`/`aarch64` means `any-arm64`, while `amd64`/`x86_64`
  means `any-x86_64`.
- If Barge places the run on this host, it runs as usual. On a machine, it takes no local slot, streams the output here, and exits with the command's code.
- Your uncommitted and untracked files go too; ignored files and Git LFS do not. A submodule is checked out on the machine at the commit its superproject records, when it is initialised and clean, recursively. Otherwise, and for Git LFS, the run refuses, or runs locally when this host satisfies the requested platform and capability needs.
- Path options such as `--manifest-path` and nextest's `--config-file` are rewritten for the machine. Any other absolute or outside-the-checkout path refuses, and most environment variables are never sent.
- `--admission-budget` covers placement and preparation, including the wait for a machine or a host build permit. `--execution-budget` bounds the run.
- **75** means the machine failed and this host cannot stand in. **76** means the result is unknown: check `barge run status` before running it again.
- `--run-result <path>`, or `OXIDE_RUN_RESULT`, writes the result as JSON for direct builds and verification commands, for local runs too.
- `exec` can place direct Cargo verification commands. Other wrapped commands stay here. On a machine, wrapper variables such as `CARGO_TARGET_DIR` stay behind, and the machine places the build and target directories.
- Remote builds return verified files to the workspace. Name binaries with `--bin` or examples with `--example`. A single binary or the package's `default-run` can be inferred. Use repeatable `--artifact <workspace-relative-file>` to name the full set of files to return for other builds. Files outside `target/` must be Git-ignored. If Cargo config sets `build.target`, pass `--target` or name the files with `--artifact`.
- `run` and other commands that need their outputs here refuse `--platform`.

The full rules are in the [workflow contract](knowledge/contracts/workflow.md#platform-runs).

## `oxide exec`

`exec` runs a tool that calls Cargo itself under Oxide's storage and profile rules:

```sh
oxide exec --profile release -- npm run tauri build
oxide exec --manifest-path crates/app/Cargo.toml -- ./scripts/package.sh
```

- Oxide's options come before `--`. For a local run, everything after `--` is run exactly as given, without a shell.
- `--profile` picks the slot and recipe only. The tool still chooses its own dev or release build.
- Final outputs go to `<workspace>/target`, or to the profile links in a converted checkout (see [configuration](configuration.md#owned-outputs)). `--output <member>` declares the complete set of output directories. Without a declaration, Oxide derives the set from the checkout's output receipt. Direct Cargo test runs with implicit placement use their slot for final binaries.
- A tool that passes its own `--target` needs a matching `--output <triple>/debug` or `--output <triple>/release`.
- The tool leads its own process group. Oxide holds the slot until that group is empty. Ctrl-C and termination signals reach the whole group.
- On macOS and Linux an independent `exec` yields its host build permit after the tool starts. Nested Oxide builds borrow one shared permit through the session, waiting if the host is at its limit. The last nested build returns it. Direct Cargo calls made by the tool do not participate in permit borrowing.
- Exit codes: the tool's own code, or 128 plus the signal number. **127** means the command was not found and **126** means it could not start.

`exec` is cooperative. A tool that sets its own build directory, changes its workspace or toolchain, or detaches with `setsid` escapes Oxide's custody, and Oxide makes no guarantee about it.

## `oxide run`

`run` builds with the recipe and then runs the program. It chooses the binary the same way `cargo run` does: `--bin`, then `--example`, then `default-run`, then the only binary. If several binaries qualify, it refuses before taking a lease. The program receives the environment `cargo run` gives it, including `CARGO_MANIFEST_DIR` and the package's `CARGO_PKG_*` values.

## `oxide status`

- `oxide status` is read-only and fast. It reports the selected pool, slots and holders (including ledger-idle slots whose Barge hold is still held by another process, when observable), waiting commands, the last recorded size of each slot and its age, the config file in use, the storage limit that applies to the selected pool (the config budget is the internal pool's; a removable pool uses the cap recorded at registration), the compiler cache's store size limit and where it comes from, and the effective host limit.
- Each slot shows recent build graphs and when they last used it. Use `oxide status --json` for the recorded slot inventory and full graph fingerprints, and for the compiler cache's mode, state, store and size limit.
- A yielded `exec` shows as holding a slot without a host build permit. A session with active borrowers shows the borrowed permit.
- `oxide status --measure` adds bounded walks of the pool, the slots, the checkout's stray output and the Cargo home, under one 60-second budget. It still writes nothing.

## `oxide pool`

`pool` manages removable drives. See [configuration](configuration.md#removable-drives) for the full workflow.

```sh
oxide pool register-removable <mount-point> --reserve <size> --cap <size> [--mode ephemeral|permanent] [--payload-dir <rel>] [--outputs-dir <rel>]
oxide pool set-mode <ephemeral|permanent>
oxide pool describe --json [--verify-container]
oxide pool recover-interrupted <slot>
```

`describe --json` prints a stable, read-only description of the registered drive (schema `oxide.pool.describe/1`). It changes nothing, and its eligibility probe is the kernel binding a build's selection makes, so it runs no `diskutil`. `--verify-container` adds the `diskutil` APFS container and role recheck that registration makes.

## `oxide outputs`

`outputs` manages where final binaries are stored when the mode is `permanent`.

```sh
oxide outputs plan              # read-only: what would change, as JSON
oxide outputs status            # read-only
oxide outputs adopt             # move this checkout's outputs to the drive
oxide outputs detach            # restore a real, empty target/
oxide outputs cancel-reservation
oxide outputs prune --dry-run   # preview removal of old output roots
oxide outputs prune --plan <file> --plan-sha256 <hex>
```

The checkout-scoped commands (`plan`, `status`, `adopt`, `detach`, `cancel-reservation`) take `--manifest-path <Cargo.toml>`. Without it, they use the same Cargo workspace as a leased build: the manifest Cargo finds from the current directory, else the one workspace the Git root's `AGENTS.md` block covers when there is no `Cargo.toml`. Several listed workspaces refuse, naming them and an example `--manifest-path`. `prune` is registry-wide and takes no `--manifest-path`.

`prune` reclaims idle owned roots after the checkout disappears or the [output retention period](configuration.md#owned-outputs) passes. Held roots and roots with uncertain ownership are kept. `--dry-run` examines every candidate and reports on stderr how many roots it examined and how many it deferred, so a partial plan never looks complete.

## `oxide clean`

```sh
oxide clean                        # remove this checkout's target/ output
oxide clean --dry-run              # list every path, change nothing
oxide clean --include-foreign      # also remove entries Oxide did not create
oxide clean -p core                # Cargo's own selected clean, on Oxide's private target
oxide clean --cargo-cache          # one pass of Cargo's cache cleanup, no network
```

A whole-target clean waits for running commands in the checkout and blocks new ones until it finishes. It never removes a shared slot. Entries that Cargo does not create in `target/` make the clean refuse, and are listed, unless you pass `--include-foreign`. `--dry-run` and `--include-foreign` cannot be combined with a selection such as `-p`.

`--cargo-cache` takes no other arguments. It runs Cargo's own cache cleanup once, with network access disabled, and it refuses when the environment or Cargo configuration could redirect or fetch. It reports one of three outcomes: `ran`, `skipped` (Cargo's own reason, such as a held lock) or `failed`. It does not report how much space was freed.

## `oxide init` and `oxide new`

- `oxide init [cargo init args] [path]` runs `cargo init` when there is no `Cargo.toml`, then adopts the project.
- `oxide new <path> [cargo new args]` runs `cargo new` and then adopts the project.

Adoption is described in [getting started](getting-started.md#2-adopt-a-project).

## Cargo versions

Oxide verifies each Cargo release before using its layout and freshness rules for shared slot reuse.

| Cargo | Shared slot reuse | Stale-unit pruning |
| --- | --- | --- |
| 1.95.0, 1.96.1, 1.97.1, 1.98.1, 1.99.1 | Yes | No (layout v1) |
| 1.100.0 | Yes | Yes (layout v2) |
| Any other release | No | No |

On any other Cargo release, Oxide still builds, but each slot is used only by its own checkout. Oxide reads the layout from the directories Cargo wrote, not from the version number alone.
