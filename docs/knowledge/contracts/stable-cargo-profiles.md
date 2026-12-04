# Stable Cargo profile recipes

## Quick without dependency debug information

`oxide build --no-dep-debug` adds `--config 'profile.dev.package."*".debug=0'`
for that `quick` invocation. The wildcard applies to packages outside the
workspace. Cargo's normal profile precedence still applies, including named
package overrides. Workspace units keep the quick `line-tables-only` recipe.
Dependency backtraces may lose file and line information, and dependency
types and variables may be unavailable in a debugger. Use `oxide build
--profile debug` for full debug information.

Cargo 1.100.0 has no environment variable for the wildcard package override.
The option is for leased Cargo commands under `quick`, including Clippy and
external subcommands that accept and apply `--config`. `oxide exec`, `debug`
and `release` refuse it. Cargo 1.100.0 fixtures exercise `check`, `build`,
`run` and `test`, including the workspace backtrace, unwinding, debug
assertions and overflow checks.

## Cargo 1.100.0 native `debug` profile

Verified in scratch fixtures on `cargo 1.100.0 (3acc79c0c 2026-11-05)` vs
`cargo 1.97.1 (c980f4866 2026-06-30)` (and `1.99.1`):

- Cargo 1.97.1 and 1.98.1 reject `--profile debug` (`profile name 'debug' is
  reserved`).
- Cargo 1.99.1 and 1.100.0 accept `--profile debug` and place outputs in
  `target/debug/`, but Cargo's native `debug` profile inherits `dev`
  (`dir-name = "debug"`):
  - Build-script (`build-override`) units still compile without `-C debuginfo`
    unless `CARGO_PROFILE_*_BUILD_OVERRIDE_DEBUG=full` is set.
  - Because `debug` inherits `dev`, `[profile.dev]` or `CARGO_PROFILE_DEV_*`
    settings apply to `--profile debug` unless overridden on `debug`.
  - `cargo test --profile debug` bypasses `[profile.test]`, whereas tuning
    `dev` preserves `[profile.test]` inheritance.
  - Child Cargo invocations inside `oxide exec --profile debug` run `dev`
    unless the tool explicitly passes `--profile debug`.
- Oxide's `--profile debug` `dev` environment recipe
  (`CARGO_PROFILE_DEV_DEBUG=full`, `CARGO_PROFILE_DEV_BUILD_OVERRIDE_DEBUG=full`
  in [workflow](workflow.md#profiles-and-strategies)) supplies full build-script
  debug information across these Cargo versions.
