//! Paths on the way to a machine. An option Cargo or nextest resolves from the
//! working directory is rewritten relative to the checkout root; anything else
//! that names a path only this host has is refused.

use std::path::{Component, Path, PathBuf};

/// Options whose value is a path resolved from the working directory.
/// `--manifest-path` and `--target` are handled with them.
const PATH_OPTIONS: [&str; 11] = [
    "--archive-file",
    "--artifact-dir",
    "--binaries-metadata",
    "--build-dir-remap",
    "--cargo-metadata",
    "--config-file",
    "--extract-to",
    "--lockfile-path",
    "--out-dir",
    "--target-dir-remap",
    "--workspace-remap",
];
const USER_CONFIG: &str = "--user-config-file";
/// nextest's value for "read no user config".
const NO_USER_CONFIG: &str = "none";
const FILTERSETS: [&str; 3] = ["-E", "--filterset", "--filter-expr"];
/// Compiler flags that take their path with no separator.
const JOINED_FLAGS: [&str; 8] = [
    "-idirafter",
    "-iframework",
    "-imacros",
    "-include",
    "-iprefix",
    "-iquote",
    "-isysroot",
    "-isystem",
];

/// One Cargo or nextest option whose value needs care.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Kind {
    /// `--manifest-path`, or Cargo's `-m`.
    Manifest,
    /// A path resolved from the working directory.
    Path,
    /// A target triple, or the path of a target specification.
    Target,
    /// `--config KEY=VALUE`, whose relative paths start at the working
    /// directory.
    Config,
    /// A nextest filterset: an expression, where `/…/` is a regex.
    Filterset,
}

/// Recognise an option, returning its flag and the value written with it.
/// `None` for the value means it is the next argument.
pub(super) fn option<'a>(
    command: &str,
    argument: &'a str,
) -> Option<(Kind, &'a str, Option<&'a str>)> {
    if argument.starts_with("--") {
        let (flag, value) = match argument.split_once('=') {
            Some((flag, value)) => (flag, Some(value)),
            None => (argument, None),
        };
        let kind = match flag {
            "--manifest-path" => Kind::Manifest,
            "--target" => Kind::Target,
            "--config" => Kind::Config,
            USER_CONFIG => Kind::Path,
            _ if PATH_OPTIONS.contains(&flag) => Kind::Path,
            _ if command == "nextest" && FILTERSETS.contains(&flag) => Kind::Filterset,
            _ => return None,
        };
        return Some((kind, flag, value));
    }
    let cluster = argument.strip_prefix('-')?;
    let joined =
        |value: &'a str| (!value.is_empty()).then(|| value.strip_prefix('=').unwrap_or(value));
    if command == "nextest" {
        let value = cluster.strip_prefix('E')?;
        return Some((Kind::Filterset, "-E", joined(value)));
    }
    // Cargo's `-m` may follow the quiet and verbose switches in one cluster.
    let value = cluster.trim_start_matches(['q', 'v']).strip_prefix('m')?;
    Some((Kind::Manifest, "-m", joined(value)))
}

/// The manifest named with Cargo's short `-m`, before any `--`.
pub(super) fn short_manifest(command: &str, arguments: &[std::ffi::OsString]) -> Option<PathBuf> {
    let mut arguments = arguments
        .iter()
        .map(|argument| argument.to_str().unwrap_or_default())
        .take_while(|argument| *argument != "--");
    while let Some(argument) = arguments.next() {
        if let Some((Kind::Manifest, "-m", value)) = option(command, argument) {
            return value.or_else(|| arguments.next()).map(PathBuf::from);
        }
    }
    None
}

/// Whether a `--target` or `CARGO_BUILD_TARGET` value is a specification file.
pub(super) fn is_target_path(value: &str) -> bool {
    value.contains('/') || value.ends_with(".json")
}

/// The value of a path option as the machine must read it: relative to the
/// checkout root.
pub(super) fn rebase(root: &Path, cwd: &Path, flag: &str, value: &str) -> Result<String, String> {
    if flag == USER_CONFIG && value == NO_USER_CONFIG {
        return Ok(value.to_owned());
    }
    let resolved = resolve(&cwd.join(value));
    let relative = resolved.strip_prefix(root).ok().and_then(Path::to_str);
    match relative {
        Some("") => Ok(".".to_owned()),
        Some(relative) => Ok(relative.to_owned()),
        None => Err(format!(
            "--platform needs {flag} inside the checkout; the local path {} is not",
            crate::config::bounded(value)
        )),
    }
}

/// The canonical form of a path whose last components may not exist yet.
fn resolve(path: &Path) -> PathBuf {
    if let Ok(resolved) = path.canonicalize() {
        return resolved;
    }
    let mut normal = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normal.pop();
            }
            component => normal.push(component),
        }
    }
    for existing in normal.ancestors() {
        if let Ok(resolved) = existing.canonicalize() {
            return match normal.strip_prefix(existing) {
                Ok(rest) if !rest.as_os_str().is_empty() => resolved.join(rest),
                _ => resolved,
            };
        }
    }
    normal
}

/// Whether a `--config` value keeps its meaning when the command starts at the
/// root instead of below it: these keys never hold a path.
pub(super) fn config_travels_from_below(config: &str) -> bool {
    let Some((key, _)) = config.split_once('=') else {
        return false;
    };
    let key = key.trim();
    ["net.", "profile.", "term."]
        .iter()
        .any(|table| key.starts_with(table))
        || [
            "build.incremental",
            "build.jobs",
            "build.rustdocflags",
            "build.rustflags",
        ]
        .contains(&key)
        || (key.starts_with("target.")
            && (key.ends_with(".rustflags") || key.ends_with(".rustdocflags")))
}

/// Whether a value names a path that means something only here: an absolute
/// path, a home path, a `file:` URL or a relative path out of the checkout.
/// Other URLs pass. This reads text, not the filesystem, so a path that exists
/// only on this host is caught wherever it is.
pub(super) fn names_local_path(value: &str) -> bool {
    let Some(text) = without_remote_urls(value) else {
        return true;
    };
    text.split(is_separator).any(|token| {
        let path = without_joined_flag(token);
        let home = path == "~" || (path.starts_with('~') && path.contains('/'));
        path.starts_with('/') || home || climbs_out(path)
    })
}

/// The value with each URL blanked, or `None` if one of them is a `file:` URL.
fn without_remote_urls(value: &str) -> Option<String> {
    let mut text = String::new();
    let mut rest = value;
    while let Some(at) = rest.find("://") {
        let (before, after) = (&rest[..at], &rest[at + 3..]);
        let scheme_at = before
            .rfind(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')))
            .map_or(0, |end| {
                end + before[end..].chars().next().map_or(1, char::len_utf8)
            });
        let scheme = &before[scheme_at..];
        if scheme.is_empty() {
            text.push_str(&rest[..at + 3]);
            rest = after;
            continue;
        }
        if scheme
            .split('+')
            .any(|part| part.eq_ignore_ascii_case("file"))
        {
            return None;
        }
        text.push_str(&before[..scheme_at]);
        text.push(' ');
        let end = after
            .find(|c: char| {
                c.is_whitespace() || matches!(c, '"' | '\'' | ',' | ']' | '}' | ')' | '\u{1f}')
            })
            .unwrap_or(after.len());
        rest = &after[end..];
    }
    text.push_str(rest);
    Some(text)
}

/// What can stand directly before a path inside a flag, list or TOML value.
/// `\u{1f}` separates `CARGO_ENCODED_RUSTFLAGS`.
fn is_separator(c: char) -> bool {
    c.is_whitespace()
        || matches!(
            c,
            '=' | '"'
                | '\''
                | '`'
                | ','
                | ':'
                | ';'
                | '['
                | ']'
                | '{'
                | '}'
                | '('
                | ')'
                | '<'
                | '>'
                | '|'
                | '@'
                | '\u{1f}'
        )
}

/// `-L/opt/lib` and `-isystem/usr/include` carry their path after the flag.
fn without_joined_flag(token: &str) -> &str {
    if let Some(path) = JOINED_FLAGS
        .iter()
        .find_map(|flag| token.strip_prefix(flag))
    {
        return path;
    }
    match token.as_bytes() {
        [b'-', letter, b'/' | b'.' | b'~', ..] if letter.is_ascii_alphabetic() => &token[2..],
        _ => token,
    }
}

/// Whether a relative path's `..` components lead above where it starts.
fn climbs_out(path: &str) -> bool {
    let mut depth = 0_usize;
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => match depth.checked_sub(1) {
                Some(above) => depth = above,
                None => return true,
            },
            _ => depth += 1,
        }
    }
    false
}
