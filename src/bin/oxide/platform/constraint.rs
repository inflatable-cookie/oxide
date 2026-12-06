//! Barge's platform grammar and canonical host names.

use barge::run::{Platform, PlatformConstraint, PlatformRequirement};

pub(crate) fn parse(value: &str) -> Result<PlatformRequirement, String> {
    let requirement = PlatformRequirement::parse(value).map_err(|error| error.to_string())?;
    if requirement.image.is_some() {
        return Err(format!("unknown need \"image\" in {value:?}"));
    }
    Ok(requirement)
}

pub(super) fn host() -> Platform {
    let PlatformConstraint::Exact { os, arch } = PlatformRequirement::parse("host")
        .expect("Barge parses host")
        .platform
    else {
        unreachable!("Barge resolves host to an exact platform")
    };
    Platform { os, arch }
}

pub(super) fn shown(platform: &Platform) -> String {
    format!("{}-{}", platform.os, platform.arch)
}
