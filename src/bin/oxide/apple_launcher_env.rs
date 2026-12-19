//! Strip SDK and search-path variables leaked by Apple's developer-tool
//! launchers (`/usr/bin/python3`, `/usr/bin/git`, etc.) on macOS (oxide#541).
//!
//! When `SDKROOT` is unset or empty, Apple's `xcode-select` stub launchers
//! inject a four-variable signature into every child process:
//! - `SDKROOT` set to `/Library/Developer/CommandLineTools/SDKs/MacOSX.sdk`
//!   (when Command Line Tools are installed) or
//!   `<developer_dir>/Platforms/MacOSX.platform/Developer/SDKs/MacOSX.sdk`
//!   (on Xcode-only hosts without Command Line Tools)
//! - `CPATH=/usr/local/include` (or `<existing>:/usr/local/include`)
//! - `LIBRARY_PATH=/usr/local/lib` (or `<existing>:/usr/local/lib`)
//! - `MANPATH` starting with one or more blocks of:
//!   `<SDKROOT>/usr/share/man`,
//!   an optional `<developer_dir>/Platforms/MacOSX.platform/usr/share/man`,
//!   `<developer_dir>/usr/share/man`, and
//!   `<developer_dir>/Toolchains/XcodeDefault.xctoolchain/usr/share/man`,
//!   followed by `:` and any pre-existing `MANPATH`.
//!
//! When `SDKROOT` was already set (even to the same SDK path), Apple's
//! launcher does not modify `CPATH` or `LIBRARY_PATH`. Requiring all four
//! variables to match, and `DEVELOPER_DIR` to be unset or empty,
//! distinguishes a leaked `SDKROOT` from a deliberate one without spawning
//! `xcrun` or `xcode-select`.

use std::process::Command;

#[cfg(any(target_os = "macos", test))]
use std::ffi::{OsStr, OsString};
#[cfg(any(target_os = "macos", test))]
use std::os::unix::ffi::OsStrExt;

#[cfg(any(target_os = "macos", test))]
const CLT_SDKROOT: &[u8] = b"/Library/Developer/CommandLineTools/SDKs/MacOSX.sdk";
#[cfg(any(target_os = "macos", test))]
const XCODE_SDKROOT_SUFFIX: &[u8] = b"/Platforms/MacOSX.platform/Developer/SDKs/MacOSX.sdk";
#[cfg(any(target_os = "macos", test))]
const LAUNCHER_CPATH: &[u8] = b"/usr/local/include";
#[cfg(any(target_os = "macos", test))]
const LAUNCHER_CPATH_SUFFIX: &[u8] = b":/usr/local/include";
#[cfg(any(target_os = "macos", test))]
const LAUNCHER_LIBRARY_PATH: &[u8] = b"/usr/local/lib";
#[cfg(any(target_os = "macos", test))]
const LAUNCHER_LIBRARY_PATH_SUFFIX: &[u8] = b":/usr/local/lib";
#[cfg(any(target_os = "macos", test))]
const MANPATH_SDK_SUFFIX: &[u8] = b"/usr/share/man";
#[cfg(any(target_os = "macos", test))]
const MANPATH_PLATFORM_SUFFIX: &[u8] = b"/Platforms/MacOSX.platform/usr/share/man";
#[cfg(any(target_os = "macos", test))]
const MANPATH_DEVELOPER_SUFFIX: &[u8] = b"/usr/share/man";
#[cfg(any(target_os = "macos", test))]
const MANPATH_TOOLCHAIN_SUFFIX: &[u8] = b"/Toolchains/XcodeDefault.xctoolchain/usr/share/man";

/// How one launcher-modified variable should be restored on a child `Command`.
#[cfg(any(target_os = "macos", test))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum VarUpdate {
    Remove,
    Set(OsString),
}

/// The full set of environment adjustments needed to undo an Apple developer
/// launcher's injected variables. `SDKROOT` is always removed when this
/// struct is produced.
#[cfg(any(target_os = "macos", test))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Sanitization {
    pub(crate) cpath: VarUpdate,
    pub(crate) library_path: VarUpdate,
    pub(crate) manpath: VarUpdate,
}

#[cfg(any(target_os = "macos", test))]
impl Sanitization {
    pub(crate) fn apply(&self, command: &mut Command) {
        command.env_remove("SDKROOT");
        apply_update(command, "CPATH", &self.cpath);
        apply_update(command, "LIBRARY_PATH", &self.library_path);
        apply_update(command, "MANPATH", &self.manpath);
    }
}

#[cfg(any(target_os = "macos", test))]
fn apply_update(command: &mut Command, name: &str, update: &VarUpdate) {
    match update {
        VarUpdate::Remove => {
            command.env_remove(name);
        }
        VarUpdate::Set(value) => {
            command.env(name, value);
        }
    }
}

/// Inspect the current process environment and, on macOS, undo the SDK and
/// search-path variables leaked by Apple's developer-tool launchers on
/// `command`. On non-macOS targets this is a no-op.
pub(crate) fn sanitize_command(command: &mut Command) {
    #[cfg(target_os = "macos")]
    {
        if let Some(sanitization) = detect_current() {
            sanitization.apply(command);
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = command;
    }
}

/// Returns `true` on macOS when the current process inherited the leaked
/// Apple developer-tool launcher `SDKROOT`, so shared daemons (such as Kache)
/// omit `SDKROOT` from their allowlisted startup environment.
pub(crate) fn inherited_sdkroot_is_leaked() -> bool {
    #[cfg(target_os = "macos")]
    {
        detect_current().is_some()
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

#[cfg(target_os = "macos")]
fn detect_current() -> Option<Sanitization> {
    detect_from(|name| std::env::var_os(name))
}

#[cfg(any(target_os = "macos", test))]
#[derive(Clone, Copy)]
enum LauncherSdk<'a> {
    Clt,
    Xcode {
        sdkroot: &'a [u8],
        dev_dir: &'a [u8],
    },
}

#[cfg(any(target_os = "macos", test))]
impl<'a> LauncherSdk<'a> {
    fn parse(bytes: &'a [u8]) -> Option<Self> {
        if bytes == CLT_SDKROOT {
            Some(Self::Clt)
        } else if let Some(dev_dir) = bytes.strip_suffix(XCODE_SDKROOT_SUFFIX) {
            is_developer_dir_prefix(dev_dir).then_some(Self::Xcode {
                sdkroot: bytes,
                dev_dir,
            })
        } else {
            None
        }
    }

    fn sdkroot(self) -> &'a [u8] {
        match self {
            Self::Clt => CLT_SDKROOT,
            Self::Xcode { sdkroot, .. } => sdkroot,
        }
    }
}

#[cfg(any(target_os = "macos", test))]
pub(crate) fn detect_from<F>(mut get: F) -> Option<Sanitization>
where
    F: FnMut(&str) -> Option<OsString>,
{
    if get("DEVELOPER_DIR").is_some_and(|value| !value.is_empty()) {
        return None;
    }
    let sdkroot = get("SDKROOT")?;
    let sdk = LauncherSdk::parse(sdkroot.as_os_str().as_bytes())?;
    let cpath = strip_appended_path(
        get("CPATH")?.as_os_str(),
        LAUNCHER_CPATH,
        LAUNCHER_CPATH_SUFFIX,
    )?;
    let library_path = strip_appended_path(
        get("LIBRARY_PATH")?.as_os_str(),
        LAUNCHER_LIBRARY_PATH,
        LAUNCHER_LIBRARY_PATH_SUFFIX,
    )?;
    let manpath = strip_launcher_manpath(get("MANPATH")?.as_os_str(), sdk)?;
    Some(Sanitization {
        cpath,
        library_path,
        manpath,
    })
}

#[cfg(any(target_os = "macos", test))]
fn strip_appended_path(value: &OsStr, exact: &[u8], suffix: &[u8]) -> Option<VarUpdate> {
    let bytes = value.as_bytes();
    if bytes == exact {
        Some(VarUpdate::Remove)
    } else {
        bytes
            .strip_suffix(suffix)
            .map(|prefix| VarUpdate::Set(OsStr::from_bytes(prefix).to_os_string()))
    }
}

#[cfg(any(target_os = "macos", test))]
fn strip_launcher_manpath(value: &OsStr, sdk: LauncherSdk<'_>) -> Option<VarUpdate> {
    let mut rest = value.as_bytes();
    let mut stripped = false;
    while let Some(next) = strip_one_manpath_block(rest, sdk) {
        rest = next;
        stripped = true;
    }
    if !stripped {
        return None;
    }
    if rest.is_empty() {
        Some(VarUpdate::Remove)
    } else {
        Some(VarUpdate::Set(OsStr::from_bytes(rest).to_os_string()))
    }
}

#[cfg(any(target_os = "macos", test))]
fn strip_one_manpath_block<'a>(bytes: &'a [u8], sdk: LauncherSdk<'_>) -> Option<&'a [u8]> {
    let (seg0, rest) = split_colon(bytes)?;
    if seg0.strip_suffix(MANPATH_SDK_SUFFIX) != Some(sdk.sdkroot()) {
        return None;
    }
    let (seg1, after1) = split_colon(rest)?;
    if let Some(dev) = seg1.strip_suffix(MANPATH_PLATFORM_SUFFIX) {
        if !is_developer_dir_prefix(dev) {
            return None;
        }
        if let LauncherSdk::Xcode { dev_dir, .. } = sdk {
            if dev != dev_dir {
                return None;
            }
        }
        let (seg2, after2) = split_colon(after1)?;
        if seg2.strip_suffix(MANPATH_DEVELOPER_SUFFIX) != Some(dev) {
            return None;
        }
        let (seg3, after3) = split_colon(after2)?;
        if seg3.strip_suffix(MANPATH_TOOLCHAIN_SUFFIX) != Some(dev) {
            return None;
        }
        Some(after3)
    } else if matches!(sdk, LauncherSdk::Clt) {
        let dev = seg1.strip_suffix(MANPATH_DEVELOPER_SUFFIX)?;
        if !is_developer_dir_prefix(dev) {
            return None;
        }
        let (seg2, after2) = split_colon(after1)?;
        if seg2.strip_suffix(MANPATH_TOOLCHAIN_SUFFIX) != Some(dev) {
            return None;
        }
        Some(after2)
    } else {
        None
    }
}

#[cfg(any(target_os = "macos", test))]
fn is_developer_dir_prefix(bytes: &[u8]) -> bool {
    bytes.len() > 1 && bytes.starts_with(b"/")
}

#[cfg(any(target_os = "macos", test))]
fn split_colon(bytes: &[u8]) -> Option<(&[u8], &[u8])> {
    let pos = bytes.iter().position(|&b| b == b':')?;
    Some((&bytes[..pos], &bytes[pos + 1..]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    const XCODE_MANPATH: &str = concat!(
        "/Library/Developer/CommandLineTools/SDKs/MacOSX.sdk/usr/share/man:",
        "/Applications/Xcode.app/Contents/Developer/Platforms/MacOSX.platform/usr/share/man:",
        "/Applications/Xcode.app/Contents/Developer/usr/share/man:",
        "/Applications/Xcode.app/Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr/share/man:"
    );

    const CLT_MANPATH: &str = concat!(
        "/Library/Developer/CommandLineTools/SDKs/MacOSX.sdk/usr/share/man:",
        "/Library/Developer/CommandLineTools/usr/share/man:",
        "/Library/Developer/CommandLineTools/Toolchains/XcodeDefault.xctoolchain/usr/share/man:"
    );

    fn env_map(pairs: &[(&str, &str)]) -> BTreeMap<&'static str, OsString> {
        let mut map = BTreeMap::new();
        for &(key, value) in pairs {
            map.insert(
                match key {
                    "DEVELOPER_DIR" => "DEVELOPER_DIR",
                    "SDKROOT" => "SDKROOT",
                    "CPATH" => "CPATH",
                    "LIBRARY_PATH" => "LIBRARY_PATH",
                    "MANPATH" => "MANPATH",
                    other => panic!("unexpected test env key: {other}"),
                },
                OsString::from(value),
            );
        }
        map
    }

    fn detect(pairs: &[(&str, &str)]) -> Option<Sanitization> {
        let map = env_map(pairs);
        detect_from(|name| map.get(name).cloned())
    }

    #[test]
    fn matches_xcode_launcher_quartet_from_plain_shell() {
        let got = detect(&[
            (
                "SDKROOT",
                "/Library/Developer/CommandLineTools/SDKs/MacOSX.sdk",
            ),
            ("CPATH", "/usr/local/include"),
            ("LIBRARY_PATH", "/usr/local/lib"),
            ("MANPATH", XCODE_MANPATH),
        ]);
        assert_eq!(
            got,
            Some(Sanitization {
                cpath: VarUpdate::Remove,
                library_path: VarUpdate::Remove,
                manpath: VarUpdate::Remove,
            })
        );
    }

    #[test]
    fn matches_xcode_only_launcher_quartet_without_clt() {
        let xcode_sdk = "/Applications/Xcode_16.4.app/Contents/Developer/Platforms/MacOSX.platform/Developer/SDKs/MacOSX.sdk";
        let xcode_only_manpath = concat!(
            "/Applications/Xcode_16.4.app/Contents/Developer/Platforms/MacOSX.platform/Developer/SDKs/MacOSX.sdk/usr/share/man:",
            "/Applications/Xcode_16.4.app/Contents/Developer/Platforms/MacOSX.platform/usr/share/man:",
            "/Applications/Xcode_16.4.app/Contents/Developer/usr/share/man:",
            "/Applications/Xcode_16.4.app/Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr/share/man:"
        );
        let got = detect(&[
            ("SDKROOT", xcode_sdk),
            ("CPATH", "/usr/local/include"),
            ("LIBRARY_PATH", "/usr/local/lib"),
            ("MANPATH", xcode_only_manpath),
        ]);
        assert_eq!(
            got,
            Some(Sanitization {
                cpath: VarUpdate::Remove,
                library_path: VarUpdate::Remove,
                manpath: VarUpdate::Remove,
            })
        );
    }

    #[test]
    fn matches_clt_only_launcher_quartet() {
        let got = detect(&[
            (
                "SDKROOT",
                "/Library/Developer/CommandLineTools/SDKs/MacOSX.sdk",
            ),
            ("CPATH", "/usr/local/include"),
            ("LIBRARY_PATH", "/usr/local/lib"),
            ("MANPATH", CLT_MANPATH),
        ]);
        assert_eq!(
            got,
            Some(Sanitization {
                cpath: VarUpdate::Remove,
                library_path: VarUpdate::Remove,
                manpath: VarUpdate::Remove,
            })
        );
    }

    #[test]
    fn restores_preexisting_user_cpath_library_path_and_manpath() {
        let manpath = format!("{XCODE_MANPATH}/opt/homebrew/share/man:");
        let got = detect(&[
            (
                "SDKROOT",
                "/Library/Developer/CommandLineTools/SDKs/MacOSX.sdk",
            ),
            ("CPATH", "/opt/homebrew/include:/usr/local/include"),
            ("LIBRARY_PATH", "/opt/homebrew/lib:/usr/local/lib"),
            ("MANPATH", &manpath),
        ]);
        assert_eq!(
            got,
            Some(Sanitization {
                cpath: VarUpdate::Set(OsString::from("/opt/homebrew/include")),
                library_path: VarUpdate::Set(OsString::from("/opt/homebrew/lib")),
                manpath: VarUpdate::Set(OsString::from("/opt/homebrew/share/man:")),
            })
        );
    }

    #[test]
    fn matches_nested_launchers_with_repeated_manpath_blocks() {
        let nested = format!("{XCODE_MANPATH}{XCODE_MANPATH}/opt/man");
        let got = detect(&[
            (
                "SDKROOT",
                "/Library/Developer/CommandLineTools/SDKs/MacOSX.sdk",
            ),
            ("CPATH", "/usr/local/include"),
            ("LIBRARY_PATH", "/usr/local/lib"),
            ("MANPATH", &nested),
        ]);
        assert_eq!(
            got,
            Some(Sanitization {
                cpath: VarUpdate::Remove,
                library_path: VarUpdate::Remove,
                manpath: VarUpdate::Set(OsString::from("/opt/man")),
            })
        );
    }

    #[test]
    fn matches_when_developer_dir_is_empty() {
        let got = detect(&[
            ("DEVELOPER_DIR", ""),
            (
                "SDKROOT",
                "/Library/Developer/CommandLineTools/SDKs/MacOSX.sdk",
            ),
            ("CPATH", "/usr/local/include"),
            ("LIBRARY_PATH", "/usr/local/lib"),
            ("MANPATH", XCODE_MANPATH),
        ]);
        assert!(got.is_some());
    }

    #[test]
    fn ignores_deliberate_sdkroot_with_same_value() {
        // Plain shell with explicit CLT SDKROOT.
        assert_eq!(
            detect(&[(
                "SDKROOT",
                "/Library/Developer/CommandLineTools/SDKs/MacOSX.sdk"
            )]),
            None
        );
        // Explicit CLT SDKROOT passed through /usr/bin/python3 or /usr/bin/git:
        // Apple's launcher sets MANPATH only and does not set CPATH or LIBRARY_PATH.
        assert_eq!(
            detect(&[
                (
                    "SDKROOT",
                    "/Library/Developer/CommandLineTools/SDKs/MacOSX.sdk"
                ),
                ("MANPATH", XCODE_MANPATH),
            ]),
            None
        );
    }

    #[test]
    fn ignores_deliberate_sdkroot_with_different_value() {
        assert_eq!(
            detect(&[
                (
                    "SDKROOT",
                    "/Applications/Xcode.app/Contents/Developer/Platforms/MacOSX.platform/Developer/SDKs/MacOSX.sdk"
                ),
                ("CPATH", "/usr/local/include"),
                ("LIBRARY_PATH", "/usr/local/lib"),
                ("MANPATH", XCODE_MANPATH),
            ]),
            None
        );
        assert_eq!(
            detect(&[
                (
                    "SDKROOT",
                    "/Applications/Xcode.app/Contents/Developer/Platforms/iPhoneOS.platform/Developer/SDKs/iPhoneOS.sdk"
                ),
                ("CPATH", "/usr/local/include"),
                ("LIBRARY_PATH", "/usr/local/lib"),
                ("MANPATH", XCODE_MANPATH),
            ]),
            None
        );
    }

    #[test]
    fn ignores_partly_matching_sets() {
        // Missing MANPATH
        assert_eq!(
            detect(&[
                (
                    "SDKROOT",
                    "/Library/Developer/CommandLineTools/SDKs/MacOSX.sdk"
                ),
                ("CPATH", "/usr/local/include"),
                ("LIBRARY_PATH", "/usr/local/lib"),
            ]),
            None
        );
        // Missing LIBRARY_PATH
        assert_eq!(
            detect(&[
                (
                    "SDKROOT",
                    "/Library/Developer/CommandLineTools/SDKs/MacOSX.sdk"
                ),
                ("CPATH", "/usr/local/include"),
                ("MANPATH", XCODE_MANPATH),
            ]),
            None
        );
        // Missing CPATH
        assert_eq!(
            detect(&[
                (
                    "SDKROOT",
                    "/Library/Developer/CommandLineTools/SDKs/MacOSX.sdk"
                ),
                ("LIBRARY_PATH", "/usr/local/lib"),
                ("MANPATH", XCODE_MANPATH),
            ]),
            None
        );
        // Unrelated CPATH (not ending in :/usr/local/include)
        assert_eq!(
            detect(&[
                (
                    "SDKROOT",
                    "/Library/Developer/CommandLineTools/SDKs/MacOSX.sdk"
                ),
                ("CPATH", "/opt/homebrew/include"),
                ("LIBRARY_PATH", "/usr/local/lib"),
                ("MANPATH", XCODE_MANPATH),
            ]),
            None
        );
        // Unrelated MANPATH
        assert_eq!(
            detect(&[
                (
                    "SDKROOT",
                    "/Library/Developer/CommandLineTools/SDKs/MacOSX.sdk"
                ),
                ("CPATH", "/usr/local/include"),
                ("LIBRARY_PATH", "/usr/local/lib"),
                ("MANPATH", "/usr/share/man"),
            ]),
            None
        );
        // Mismatched developer dir across MANPATH segments
        let mismatched = concat!(
            "/Library/Developer/CommandLineTools/SDKs/MacOSX.sdk/usr/share/man:",
            "/Applications/Xcode.app/Contents/Developer/Platforms/MacOSX.platform/usr/share/man:",
            "/Library/Developer/CommandLineTools/usr/share/man:",
            "/Applications/Xcode.app/Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr/share/man:"
        );
        assert_eq!(
            detect(&[
                (
                    "SDKROOT",
                    "/Library/Developer/CommandLineTools/SDKs/MacOSX.sdk"
                ),
                ("CPATH", "/usr/local/include"),
                ("LIBRARY_PATH", "/usr/local/lib"),
                ("MANPATH", mismatched),
            ]),
            None
        );
    }

    #[test]
    fn ignores_when_developer_dir_is_set() {
        for developer_dir in [
            "/Library/Developer/CommandLineTools",
            "/Applications/Xcode.app/Contents/Developer",
            "/opt/custom/Developer",
        ] {
            assert_eq!(
                detect(&[
                    ("DEVELOPER_DIR", developer_dir),
                    (
                        "SDKROOT",
                        "/Library/Developer/CommandLineTools/SDKs/MacOSX.sdk"
                    ),
                    ("CPATH", "/usr/local/include"),
                    ("LIBRARY_PATH", "/usr/local/lib"),
                    ("MANPATH", XCODE_MANPATH),
                ]),
                None,
                "DEVELOPER_DIR={developer_dir}"
            );
        }
    }

    #[test]
    fn ignores_plain_shell_environment() {
        assert_eq!(detect(&[]), None);
    }

    #[test]
    fn apply_sets_and_removes_expected_command_env_entries() {
        let sanitization = Sanitization {
            cpath: VarUpdate::Remove,
            library_path: VarUpdate::Set(OsString::from("/opt/lib")),
            manpath: VarUpdate::Remove,
        };
        let mut cmd = Command::new("true");
        sanitization.apply(&mut cmd);
        let envs: BTreeMap<&OsStr, Option<&OsStr>> = cmd.get_envs().collect();
        assert_eq!(envs.get(OsStr::new("SDKROOT")), Some(&None));
        assert_eq!(envs.get(OsStr::new("CPATH")), Some(&None));
        assert_eq!(
            envs.get(OsStr::new("LIBRARY_PATH")),
            Some(&Some(OsStr::new("/opt/lib")))
        );
        assert_eq!(envs.get(OsStr::new("MANPATH")), Some(&None));
    }
}
