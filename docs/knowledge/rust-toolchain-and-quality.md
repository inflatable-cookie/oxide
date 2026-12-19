# Rust toolchain and quality

The repository pins the already-installed Rust 1.100.0 toolchain in
[`rust-toolchain.toml`](../../rust-toolchain.toml). The selected compiler is
`rustc 1.100.0` and its matching Cargo is `cargo 1.100.0`; this is the local
development and validation toolchain. The pin also declares the `clippy` and
`rustfmt` components used by the local lint and formatting checks.

Tom's ruling, 2026-11-19, supersedes the 2026-10-09 initial minimum: Oxide's own
toolchain and minimum supported Rust version are **1.100.0**. Package manifests
must declare `rust-version = "1.100.0"`. The recorded checks exercised this
compiler after Cargo 1.100.0 became a verified release (oxide#334). Supporting
an older compiler requires deliberate compatibility validation and a revised
policy.
This minimum governs building Oxide itself; consumer project compilers remain
independently resolved inputs to their build-storage identity. The Cargo
releases the freshness gate, stray detection and dep-info decoder support are
listed in the [Cargo version matrix](contracts/workflow.md#cargo-version-matrix).

Moving the pin changed only Oxide's own build. Oxide still reads other projects'
Cargo releases independently.
`clean --cargo-cache` is qualified on both Cargo 1.97.1 (`c980f4866`) and Cargo
1.100.0 (`3acc79c0c`), so it also runs inside Oxide's own pinned 1.100.0
checkout ([Cargo home hygiene](contracts/workflow.md#cargo-home-hygiene)).

The unpublished root package uses Rust edition 2021 and declares
`rust-version = "1.100.0"`. Its internal name is `oxide-storage`; the package
remains `publish = false`, and its public identity and distribution rules are
in the [release contract](contracts/release.md).
It contains a Unix-only local storage library, the unpublished `oxide` binary
(the standalone lease binary was retired in oxide#102; the storage-inventory
binary in oxide#340), and pins `sha2` `=0.11.3` for
persisted lease-token hashes. It pins `longhorn-storage-layout` to Longhorn tag
`v0.7.0` (oxide#385), which also locks `longhorn-core` 0.7.0. It pins `toml` `=1.2.1` for deserializing Oxide and Cargo configuration,
including the configuration used by [`clean --cargo-cache`](contracts/workflow.md#cargo-home-hygiene).

Since oxide#314 the package depends on Barge's lean storage core through `barge`
and platform runs through `barge-machine`. Both are pinned to
`5b6e193e551439e735d526a18c760918eb2141a5` in [`Cargo.toml`](../../Cargo.toml).
The revision includes the lean core, adopted-root seam, under-lock eviction
identity checks and read-only account opener (Barge PRs 65, 66, 68 and 67), plus
support for the short RAM volume layout and warning-and-skip handling for
unparseable volume entries, plus the optional `budget_s` pass budget in
`maintain-config.json` (Barge PR #291), plus timestamp-only root activity
writes that replace atomically without a flush while ownership markers, size
records, pins and areas stay durable (Barge PR #294), plus placement reclaim of
ended machine leases whose owner has ended or whose hold was released and is
not held now (Barge PR #303; uncertain evidence keeps the lease), plus the
additive machine-load `presence_source` and its wording in placement skip
reasons, so a presence-file hold names its real origin instead of only the
compatibility `idle_monitor` activity source (Barge PR #304), plus daemon reply
authentication with pairing identities, so a remote run requires MAC-signed
`/v1/state` and refuses an unsigned daemon at the connecting stage with that
reason (Barge PR #295), and the container-engine `CommandFailed` status added
to Colima's probe failures (Barge PR #306; Oxide matches neither type), plus
new roots published by an atomic rename from a marked hidden sibling (barge#307),
explicit unlock of a dropped hold that was never made inheritable, a reported
`native_isolation` refusal before source sync, and `Hold::release` with a known
size beside the public `tree_bytes` (Barge PR #355). A stuck
reservation can be freed explicitly with `barge run return <id>`. `Cargo.lock` records Barge and its dependency
closure. Offline builds use the locked Barge source in Cargo's cache, as they do
for Longhorn.

Oxide's Cargo invocations set `CARGO_BUILD_BUILD_DIR` to the storage-owned build
directory and keep `CARGO_TARGET_DIR` in the checkout. That setting is stable
from Cargo 1.91, and the pinned Cargo 1.100.0 supports it. Cross-checkout
correctness is qualified only to the limits in
[qualification readiness](qualification-readiness.md). See
[storage boundaries](architecture.md).

Repository validation selectors are listed in [`AGENTS.md`](../../AGENTS.md).
[`Cargo.toml`](../../Cargo.toml) enables Clippy's `all` and `pedantic` groups,
flags `dbg!` and `todo!`, and warns on unsafe code outside documented FFI
exceptions. [`deny.toml`](../../deny.toml) checks RustSec advisories, licence
identifiers, duplicate versions, wildcard requirements and dependency sources.
Git dependencies must come from named repositories and use a tag or revision.
The release profile carries no diagnostic allowance: `effigy
rust:compile-release` compiles the binaries with `RUSTFLAGS='-D warnings'`, so
an unused import, an unneeded `mut` or an item only a debug build reaches fails
the check instead of becoming noise in the profile Oxide is installed from
(oxide#223). Cargo still caps dependency lints, so that gate covers this
workspace package only. An item kept for a debug or test caller is gated with
the same `cfg` that caller compiles under (`#[cfg(debug_assertions)]` for proof
hooks and controls, `#[cfg(test)]` for test seams), never with a broad `allow`,
so no gate can hide an item from the build that uses it.
The [stable Cargo profiles contract](contracts/stable-cargo-profiles.md)
records the supported development recipes and their trade-offs.
