# Configuration

Oxide works with no configuration. This page covers the settings you can change: where the pool lives, how large it may grow, how many builds run at once, and how to use a removable drive or keep final outputs off the internal disk.

Precedence is **environment variables, then the config file, then built-in defaults**.

## Config file

| Platform | Location |
| --- | --- |
| macOS | `~/Library/Application Support/oxide/config/config.toml` |
| Elsewhere | `$XDG_CONFIG_HOME/oxide/config.toml`, or `~/.config/oxide/config.toml` when `XDG_CONFIG_HOME` is unset or relative |

Set `OXIDE_CONFIG` to an absolute path to use a different file. On macOS, `~/.config/oxide/config.toml` is never read, and `oxide status` says so.

The file holds machine settings only. It may be up to 64 KiB, and unknown keys are refused, so a typo fails loudly instead of being ignored:

```toml
[pool]
path = "~/oxide-pool"   # absolute after ~ expansion; no "." or ".." components
budget = "100GB"        # or a whole number of bytes
max_active = 3          # integer from 1 to 32

[compiler_cache]
mode = "auto"           # or "off"
max_size = "300GiB"     # optional: size limit of the compiler cache store, 5 GiB to 16 TiB

[outputs]
idle_ttl_days = 7       # positive whole days since last use
```

All keys are optional.

## Pool location

The pool holds build slots, its ledger and its control records. Its default location is:

- macOS: `~/Library/Caches/oxide/build-pool`
- Elsewhere: `$XDG_CACHE_HOME/oxide/build-pool`, or `~/.cache/oxide/build-pool` when `XDG_CACHE_HOME` is unset

Set a different location with `[pool] path` or `OXIDE_POOL`. Oxide refuses a pool path that:

- contains a `.` or `..` component
- lies inside a Git work tree
- lies under `/Volumes` without being a registered removable volume

An explicit pool path that does not exist is refused rather than created silently. Set `OXIDE_POOL_CREATE=1` to allow creation, or place the path inside `OXIDE_TASK_SCRATCH_ROOT`. The default pool is created on first use.

## Size budget

The internal pool has a soft budget, 100 GB by default. Set it with `[pool] budget`, or for one session with `OXIDE_POOL_CAP`. The budget applies only to the internal pool, including when it is the fallback for an absent drive. A [removable drive's](#removable-drives) pool is bound by the `--cap` recorded when the drive was registered, and `[pool] budget` does not change it. `oxide status` prints the limit that applies to the selected pool, and labels the config budget as the internal pool's. Sizes are whole bytes, or whole decimal or binary units (`KB`, `MB`, `GB`, `TB`, `KiB`, `MiB`, `GiB`, `TiB`) from 1 MiB to 16 TiB.

The budget is not a quota. When a build needs room, Oxide evicts whole idle slots until the pool is under budget. If only slots that are in use remain, the build waits. A running build may go over the budget.

Oxide also protects the host's disk. It creates no pool when less than 20 GiB is free, and a running build is stopped if free space falls to 22 GiB.

## Concurrent builds

`max_active` limits how many leased builds run at once on the host.

- Default on macOS: `min(4, max(2, floor(physical cores / 4)))`.
- Default elsewhere, or when the core count is unavailable: 2.
- Valid range: 1 to 32.
- Set it with `[pool] max_active` or, for one session, `OXIDE_MAX_ACTIVE`.

Commands beyond the limit wait in first-in, first-out order. `oxide status` lists them.

## Compiler cache

In `auto` mode, Oxide uses Kache on `PATH` for leased Cargo commands when it can establish an isolated store and daemon. Set `[compiler_cache] mode = "off"` or `OXIDE_COMPILER_CACHE=off` to disable it. `OXIDE_COMPILER_CACHE=auto` overrides the file. [Barge in-slot commands](knowledge/contracts/workflow.md#barge-in-slot-execution) also use isolated Kache when `kache` is on `PATH` and `BARGE_SHARED_CACHE_DIR` names an existing directory; inherited wrapper or Kache settings can disable setup.

For local leases, Oxide keeps its private Kache store beside the selected pool's payload, on the same volume, and uses a private runtime and local-only config. An owner-only wrapper restores the isolated settings after Cargo applies its configuration and disables Kache target-directory maintenance. Existing Kache settings are not imported. If a Kache config, host config, socket, runtime or store environment variable is set, a host config exists, or private setup cannot be verified, Oxide bypasses Kache and reports why. `oxide status` shows the cache decision and the store's size limit, and `oxide status --json` has the same facts under `compiler_cache`. Status states the limit without scanning the store.

### Compiler cache size limit

With no `max_size`, Oxide sets no size for the store and Kache's default applies: 5% of the volume, between 5 GiB and 100 GiB. Set `[compiler_cache] max_size` to choose another limit. It takes whole bytes or whole decimal or binary units, from 5 GiB to 16 TiB; zero, an unreadable value or one outside that range makes Oxide refuse to run and name the line. The existing store is reused. Barge in-slot runs keep their own fixed 12 GiB limit.

- The limit is separate from `[pool] budget`. Neither counts the other, and the [host reserve](#size-budget) (no pool below 20 GiB free, running builds stopped at 22 GiB) still applies to the whole volume. Choose a limit the volume can hold beside the pool.
- Disk use can stay above the limit, because a file shared with a slot frees nothing when Kache evicts it.
- Changing the value needs no restart and no second daemon. The next build rewrites the private Kache config, and the running daemon notices within about 15 seconds, finishes the compiles it is running, restarts and reads the new limit. Builds already running keep working and follow it. Until the daemon next has no request running it still holds the old limit. Lowering the limit makes the daemon trim the store down in the background soon after it restarts. The [contract](knowledge/contracts/workflow.md#compiler-cache-size-limit) has the details.
- A larger store makes Kache's index and clean-ups bigger and slower. Kache documents no maximum size.
- **Rolling back:** an Oxide version without this setting refuses to run while the key is in the file (`unknown field`). Remove the line first. `OXIDE_ALLOW_RUSTC_WRAPPER=1` instead keeps the inherited wrapper as an unqualified opt-in.

## Environment variables

| Variable | Purpose |
| --- | --- |
| `OXIDE_CONFIG` | Absolute path of an alternative config file. |
| `OXIDE_POOL` | Pool path. Overrides `[pool] path`. |
| `OXIDE_POOL_CREATE=1` | Allow creating an explicit pool path that does not exist yet. |
| `OXIDE_POOL_CAP` | Budget for a new pool. An existing pool keeps the budget recorded when it was created. |
| `OXIDE_MAX_ACTIVE` | Host-wide limit on active builds, from 1 to 32. |
| `OXIDE_COMPILER_CACHE` | `auto` (default) or `off`; overrides `[compiler_cache] mode`. |
| `OXIDE_ALLOW_RUSTC_WRAPPER=1` | Keep an inherited `rustc` wrapper such as sccache. Leased builds bypass it by default. When you keep it, Oxide's interruption and toolchain-identity guarantees no longer cover the build. |
| `OXIDE_RUN_RESULT` | File to write result JSON for direct `oxide check`, `clippy`, `test` or `nextest run`. `--run-result` wins. |
| `OXIDE_SLOT_KEY_DEBUG` | `1` prints the slot key inputs to stderr, including checkout and output paths. |
| `OXIDE_TIMING` | `1` prints per-command phase timing; `trace` also records admission-lock intervals. |
| `OXIDE_TRACE_RELEASE=1` | Print phase lines to stderr for command closeout diagnosis. |
| `OXIDE_VERBOSE=1` | Include internal pool, budget, slot-size, cache-path, temp and flush timing details in the post-build summary. |

Oxide colours stderr summaries, warnings and errors when stderr is a terminal, or when `CLICOLOR_FORCE=1` or `CARGO_TERM_COLOR=always` is set. `NO_COLOR` or `CARGO_TERM_COLOR=never` disables colour.

Pools written by the retired sparse-image backend are refused with a message, and `oxide status` lists them as legacy. Nothing in them is changed or deleted.

## Machines for platform runs

Oxide adds no machine configuration. Machines come from Barge's registry, and targets from `run-targets.json` in Barge's account directory (`BARGE_STATE_DIR`, or Barge's default, `~/Library/Application Support/barge` on macOS). Set them up with Barge.

## macOS and Time Machine

On macOS, Oxide checks whether the pool is excluded from Time Machine before a build writes to it, and excludes it if needed. A build refuses to start if Oxide cannot confirm the exclusion. Spotlight is not changed.

## Removable drives

On macOS, an APFS volume on a removable drive can hold the pool, so the internal disk does less writing.

```sh
oxide pool register-removable <mount-point> --reserve <size> --cap <size> [--mode ephemeral|permanent] [--payload-dir <rel>] [--outputs-dir <rel>]
oxide pool set-mode permanent
oxide pool describe --json
```

- **Registration** records the volume's mount point and UUID, the mode, the free-space reserve and the budget. A different UUID or path is refused. Only one drive can be registered.
- **Layout.** The pool's payload and output roots live under the volume root,
  at `oxide-pool` and `oxide-outputs` by default. Each path has at most eight
  names, with no `.`, `..`, empty names, or leading `/`. The paths must be
  distinct and neither may contain the other.
- **Modes.** `ephemeral` (the default) keeps final outputs in the project's `target/` on the internal disk. `permanent` moves them to the drive (see [owned outputs](#owned-outputs)). Both modes use the same checks.
- **Selection.** A build uses the drive only when it is mounted, its UUID matches and it is writable. When the drive is absent, Oxide falls back to the internal pool and prints a warning. A different drive under the same mount point is refused.
- **Free space.** Space below the reserve starts pruning. It does not block a build unless pruning cannot recover enough.
- **Removal.** Unplugging the drive during a build stops that build and reports the lost volume. A slot whose writers cannot be confirmed as stopped stays held. `oxide pool recover-interrupted <slot>` releases it once you are sure nothing is writing to it.
- `oxide pool describe --json` reports the registration without changing anything. Tools that need the drive should read it rather than guess at mount points. Its checks are the same kernel ones a build makes, so it is a few milliseconds; `--verify-container` adds the `diskutil` APFS container and role recheck at registration's cost.

## Owned outputs

In `permanent` mode, Oxide places a checkout's final binaries on the registered drive and links them into the project. Oxide owns those links and only follows links that point at its own marked directories.

- **Roots** live at `<mount-point>/<outputs-dir>/<project>-<checkout id>/`, where `<outputs-dir>` is `oxide-outputs` unless the registration names another directory. If the drive is unavailable, outputs stay in `<checkout>/.oxide-outputs/local/`.
- **Git rules.** Before the first link is published, Git must ignore the member paths (`target/debug`, `target/release`, and their triple variants). A rule such as `/target` covers them. A tracked or negated path does not. `oxide init` adds `/.oxide-outputs/` for the local fallback root, but leaves other rules alone and never adds `target/` rules. If the rules are missing, an explicit adoption refuses and names the fix. Automatic conversion leaves the checkout unconverted and prints one notice.
- **Automatic conversion.** A fresh checkout with no existing `target/` converts itself on its first build when the permanent drive is usable and the checkout is not already on that drive. Existing output is never moved. Explicit adoption remains available on the drive; already adopted checkouts can opt out with `oxide outputs detach`.
- **Commands.** `oxide outputs status` and `oxide outputs plan` are read-only. `oxide outputs adopt` converts a checkout explicitly. `oxide outputs detach` restores a real, empty `target/` and keeps every output that is already on the drive. Those checkout commands take `--manifest-path <Cargo.toml>` and otherwise resolve the workspace from the working directory or the Git root's `AGENTS.md` block, like a build. `oxide outputs prune` removes old output roots. Use `--dry-run` first, then apply the exact plan with `--plan <file> --plan-sha256 <hex>`.
- **Retention.** Owned output roots expire when their checkout disappears or after `[outputs] idle_ttl_days` without use. Oxide checks in the background as builds finish. The next build recreates expired outputs and repairs the owned links.
- **Limits.** A single command handles at most eight member directories, and a checkout's output receipt records at most 32.

For a checkout that should keep its output on the internal disk, run `oxide outputs detach`.

## Cargo home cleanup

`oxide clean --cargo-cache` runs one pass of Cargo's own cleanup of the Cargo home (`CARGO_HOME`, or `~/.cargo`). It refuses when the environment or Cargo configuration could disable the cleanup, redirect or fetch from the network, or change sources, registries or credentials. It also refuses when `Cargo.lock` is missing, oversized, or pulls from anything other than crates.io, and when the workspace is not covered by Oxide's guidance block. See [commands](commands.md#oxide-clean) for the outcomes.
