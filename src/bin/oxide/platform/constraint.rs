//! The `--platform` constraint.

use barge::run::{Platform, PlatformConstraint};
use barge::state::validate_name;

/// `os-arch`, `os-any` or `any`, the forms of Barge's `run-targets.json`.
/// Barge exposes no parser for them, so this is Oxide's; its names follow
/// Barge's rule and Barge's matcher applies the architecture equivalences
/// (`arm64`/`aarch64`, `amd64`/`x86_64`). `darwin` is accepted for `macos`.
pub(crate) fn parse(value: &str) -> Result<PlatformConstraint, String> {
    if value == "any" {
        return Ok(PlatformConstraint::Any);
    }
    let invalid = || {
        format!(
            "{value:?} is not a platform; use os-arch (linux-x86_64, darwin-arm64), os-any (linux-any) or any"
        )
    };
    let (os, arch) = value.split_once('-').ok_or_else(invalid)?;
    validate_name("platform OS", os)
        .and_then(|()| validate_name("platform architecture", arch))
        .map_err(|_| invalid())?;
    if os == "any" {
        return Err(invalid());
    }
    let os = if os == "darwin" { "macos" } else { os }.to_owned();
    Ok(match arch {
        "any" => PlatformConstraint::Os(os),
        arch => PlatformConstraint::Exact {
            os,
            arch: arch.to_owned(),
        },
    })
}

/// The platform this binary runs on, as Barge compares it.
pub(super) fn host() -> Platform {
    Platform {
        os: std::env::consts::OS.to_owned(),
        arch: std::env::consts::ARCH.to_owned(),
    }
}

pub(super) fn shown(platform: &Platform) -> String {
    format!("{}-{}", platform.os, platform.arch)
}
