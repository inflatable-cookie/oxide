# Release contract

## Operator ruling (2026-11-20)

Tom ruled how Oxide goes public:

- The repository is public on GitHub as `inflatable-cookie/oxide`, under the MIT licence in `LICENSE` (copyright inflatable-cookie).
- The name `oxide` is kept for the repository and the binary. The package stays `publish = false` and is not published to crates.io.
- Releases are git tags with prebuilt binary tarballs published on GitHub Releases via explicit `workflow_dispatch`.
- The README states that Oxide is not affiliated with Oxide Computer Company or `oxidecomputer/oxide.rs`.

Supported toolchains are stated in the README: Rust 1.100.0 builds Oxide, and consumer projects are supported on Cargo 1.95.0 through 1.100.0.

Creating a tag, bumping the version in `Cargo.toml` and changing release workflows still need explicit scoped authority. An approved implementation brief does not grant that authority.

## GitHub Actions workflows (2026-11-21; updated 2026-12-23)

Tom authorized adding `.github/workflows/ci.yml` and `.github/workflows/release-binaries.yml` on 2026-11-21.

On 2026-12-23, Tom ruled that `Test (macOS)` no longer runs on `pull_request` or `push` because GitHub macOS arm64 runner waits and acquisition cancellations stalled approved PRs and `main` pushes. Authors already run the full suite locally on macOS (`effigy rust:barge-adoption`). The GitHub macOS suite moved to a separate workflow (`.github/workflows/macos-tests.yml`) that runs nightly on `main` and on `workflow_dispatch`, and `release-binaries.yml` refuses to release unless that suite succeeded for the exact commit being released.

The workflows pin `dtolnay/rust-toolchain` to a full commit SHA. The action
installs the Rust channel declared in `rust-toolchain.toml`.

### Continuous integration (`.github/workflows/ci.yml`)

- Triggers on `pull_request` (`opened`, `synchronize`, `reopened`), `push` to `main`, and `workflow_dispatch`, with `permissions: contents: read`, cancelling superseded runs per PR or ref.
- Runs two jobs:
  - `lint` (`ubuntu-24.04`) installs `clippy` and `rustfmt`, checks formatting
    and runs `cargo clippy --workspace --all-targets --all-features -- -D warnings`.
    It also checks all workspace targets, builds the release binary with warnings
    denied, validates changelog fragments and runs the changelog and dogfood script tests.
  - `check-linux` (`ubuntu-24.04`): runs `cargo check --workspace --all-targets --locked`,
    `RUSTFLAGS='-D warnings' cargo build --release --locked --bin oxide`, and
    targeted session tests in an owner-only scratch directory (`TMPDIR`, `TMP`,
    `TEMP`, `OXIDE_TASK_SCRATCH_ROOT`, `OXIDE_TEST_INTERNAL_ROOT`):
    `cargo test --locked --bin oxide session_broker -- --test-threads=1` and
    `cargo test --locked --test cli_papercuts nested_sessions -- --test-threads=1`.
    The rest of the library, binary and integration suites remain macOS-only for
    now.

Run `effigy rust:clippy` locally for the same lint policy. The local
dependency gates are `effigy rust:machete` and `effigy rust:deny`.
See [Rust toolchain and quality](../rust-toolchain-and-quality.md) for the
workspace lint and dependency policies.

### Nightly macOS suite (`.github/workflows/macos-tests.yml`)

- Separate workflow so pull requests never wait on or show a pending or skipped macOS check, and pushes to `main` cannot cancel a nightly or dispatched run.
- Triggers solely on nightly `schedule` (`17 4 * * *`, 04:17 UTC) on `main` and on `workflow_dispatch`.
- Concurrency group `${{ github.workflow }}-${{ github.ref }}` with `cancel-in-progress: false`.
- Minimal read-only permissions: `contents: read` at workflow level; `check` sets `actions: read` only, so `test-macos` receives only `contents: read`.
- Runs two jobs:
  - `check` (`ubuntu-24.04`): always enables `test-macos` on `workflow_dispatch`. On `schedule`, it checks completed `schedule`/`workflow_dispatch` runs of `macos-tests.yml` for `main` at the exact `github.sha`, skipping `test-macos` only when the latest executed (non-skipped) `Test (macOS)` job concluded `success` (noting the prior passing run in `$GITHUB_STEP_SUMMARY`). API or parsing failures fail `check` so a missed or unreadable run never appears as a pass.
  - `test-macos` (`macos-15`, job name `Test (macOS)`): installs Cargo `1.97.1` alongside the pinned toolchain and runs `cargo test --workspace --locked -- --test-threads=1` with a clean canonical `0700` scratch root (`TMPDIR`, `TMP`, `TEMP`, `OXIDE_TASK_SCRATCH_ROOT`, `OXIDE_TEST_INTERNAL_ROOT`).
- If GitHub never starts a nightly run or cancels it while acquiring a runner, no passing `Test (macOS)` job is recorded for that night; it stays visible as not run or cancelled, never as a pass.

### Binary releases (`.github/workflows/release-binaries.yml`)

- **Explicit dispatch only:** triggered solely by `workflow_dispatch` with required input `tag` (an existing annotated `vX.Y.Z` semver tag). Tag pushes and branch pushes never auto-publish releases. Workflow-level permissions are `contents: read`; `gates` adds `actions: read`, `build` inherits `contents: read`, and `release` declares `contents: write`.
- **`gates` job:** checks out the requested tag, verifies it is an annotated `tag` object matching `Cargo.toml`'s `[package]` `version` for `oxide-storage`, exports the commit the tag resolves to as the `commit` output, refuses if a GitHub Release for that tag already exists, verifies that `.github/workflows/macos-tests.yml` has a latest completed non-skipped `Test (macOS)` job with `conclusion: success` (from `schedule` or `workflow_dispatch`) for that exact `commit`, and runs `cargo fmt --all -- --check`, `python3 scripts/changelog.py check`, and `RUSTFLAGS='-D warnings' cargo build --release --locked --bin oxide`. Any missing, skipped-only, failed, cancelled, mismatched-commit, ambiguous, incomplete, or unreadable macOS check refuses the release; the planner dispatches `macos-tests.yml` for the target commit first when no passing run exists for it.
- **`build` matrix** (fail-fast, pinned toolchain from `rust-toolchain.toml`):
  - `aarch64-apple-darwin` on `macos-15` (native)
  - `x86_64-apple-darwin` on `macos-15-intel` (native)
  - `x86_64-unknown-linux-gnu` on `ubuntu-22.04` (native)
  - `aarch64-unknown-linux-gnu` on `ubuntu-22.04` (cross-compiled via `taiki-e/setup-cross-toolchain-action@v1`)
  Each build compiles `oxide` with `RUSTFLAGS='-D warnings' cargo build --release --locked --bin oxide --target <target>` and sets the release stamp `OXIDE_RELEASE_PIN` (the `gates` `commit`) and `OXIDE_RELEASE_TAG` (the tag), after checking that `HEAD` is that commit. Native binaries are smoke-tested: `--version` must name that commit and tag, must carry the unverified-release provenance line, and must not report a verified install receipt; `--help` must run. The build then packages `oxide-<tag>-<target>.tar.gz` containing `oxide`, `LICENSE` and `README.md`, and uploads the artifact.
- **`release` job:** downloads all four tarballs, writes and verifies `SHA256SUMS.txt` (`sha256sum -c`), extracts the `[<version>]` section from `CHANGELOG.md` (falling back to `--generate-notes` if empty), re-checks that the release does not already exist, and publishes the GitHub Release via `gh release create --verify-tag`.

## Local installation

The planner canaries a staged, pushed-main pin on the live pool before installing
a storage-affecting build. Install and reinstall accept `--require-canary`
to enforce a same-pin PASS less than an hour old. See
[dogfooding in Oxide's repository](workflow.md#dogfooding-in-oxides-repository)
for the timing limits, receipt rules and compatibility check.

## Unreleased changes

Each pull request adds one short entry at `changelog.d/<task-or-PR>-<slug>.<type>.md`. The type is `added`, `changed`, `fixed`, `removed` or `security`; keep the body to one entry of a line or two, written without a leading bullet (`- `, `* `, `+ `), because fold adds the bullet and `changelog:check` rejects a fragment that carries one. Keep the `[Unreleased]` section in `CHANGELOG.md` empty. Run `effigy changelog:check` as part of `effigy docs:check`.

The repository-owned checker, `scripts/changelog.py`, originated in Northstar's
published PR #81 merge `9f5d50a15c71f6f3ee269f65ba0222009996af9b` at
`skills/northstar/scripts/changelog.py`. Oxide's version adds local hardening:
atomic folding and rejection of incomplete changelog flags, covered by
`tests/script_regressions.rs`. Its synthetic CLI test is based on
`scripts/changelog.test.sh` from that merge; temporary-directory allocation
honors the run's `TMPDIR`.

Release preparation may fold fragments only with existing explicit release authority, using `effigy changelog:fold --version <x.y.z> [--date YYYY-MM-DD]` (add `--dry-run` to preview). The fold command inserts a stable type/name-ordered release section, removes folded fragments and keeps `changelog.d/.gitkeep`. Do not fold fragments as part of ordinary pull requests.
