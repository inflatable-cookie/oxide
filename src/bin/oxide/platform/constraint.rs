//! Barge's platform grammar and canonical host names.

use barge::run::{Platform, PlatformConstraint};

pub(crate) fn parse(value: &str) -> Result<PlatformConstraint, String> {
    value
        .parse::<PlatformConstraint>()
        .map_err(|error| error.to_string())
}

pub(super) fn host() -> Platform {
    let PlatformConstraint::Exact { os, arch } = "host".parse().expect("Barge parses host") else {
        unreachable!("Barge resolves host to an exact platform")
    };
    Platform { os, arch }
}

pub(super) fn shown(platform: &Platform) -> String {
    format!("{}-{}", platform.os, platform.arch)
}
