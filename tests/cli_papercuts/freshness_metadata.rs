//! A real Cargo probe across two refused slots and one usable slot.

use super::test_outputs::{oxide_command, oxide_in, summary_slot};
use super::Scratch;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

const BAD_FINGERPRINT: &str = "invalid fingerprint JSON";
const IGNORED_TARGET: &str = "src/bin/extra.rs is not visible to Git";

fn git(app: &Path, args: &[&str]) {
    let output = Command::new("git")
        .current_dir(app)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args([
            "-c",
            "user.name=fixture",
            "-c",
            "user.email=fixture@example.invalid",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "{args:?}: {output:?}");
}

fn fingerprints(dir: &Path, paths: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        if entry.file_type().unwrap().is_dir() {
            fingerprints(&entry.path(), paths);
        } else if entry.file_name() == "lib-fixture.json" {
            paths.push(entry.path());
        }
    }
}

/// Refuse the two most recently used slots on a corrupt fingerprint. The
/// oldest one is usable and must still pass the whole cross-checkout gate.
fn slots(root: &Path) -> (PathBuf, String) {
    let app = root.join("app");
    fs::create_dir_all(app.join("src/bin")).unwrap();
    fs::create_dir_all(app.join("member/src")).unwrap();
    fs::write(app.join(".gitignore"), "/target\n/src/bin/\n").unwrap();
    fs::write(app.join("src/lib.rs"), "pub fn value() -> u8 { 1 }\n").unwrap();
    fs::write(app.join("member/src/lib.rs"), "").unwrap();
    fs::write(
        app.join("Cargo.toml"),
        "[package]\nname='fixture'\nversion='0.1.0'\nedition='2021'\n\
         [workspace]\nmembers=['member']\n",
    )
    .unwrap();
    fs::write(
        app.join("member/Cargo.toml"),
        "[package]\nname='member'\nversion='0.1.0'\nedition='2021'\n",
    )
    .unwrap();
    fs::write(
        app.join("Cargo.lock"),
        "version = 4\n\n[[package]]\nname = \"fixture\"\nversion = \"0.1.0\"\n\n\
         [[package]]\nname = \"member\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    git(&app, &["init", "-q"]);
    git(&app, &["add", "."]);
    git(&app, &["commit", "-qm", "fixture"]);
    let peers = ["second", "third", "reader"].map(|name| root.join(name));
    for path in &peers {
        git(
            &app,
            &["worktree", "add", "-q", "--detach", path.to_str().unwrap()],
        );
    }
    let mut damaged = Vec::new();
    let mut slot_ids = Vec::new();
    for owner in [&app, &peers[0], &peers[1]] {
        let (_, stderr) = oxide_in(root, owner, &["check", "--locked"]);
        slot_ids.push(summary_slot(&stderr).to_owned());
        let mut paths = Vec::new();
        fingerprints(&root.join("pool/payload/slots"), &mut paths);
        let mut new = paths
            .into_iter()
            .filter(|path| !damaged.iter().any(|(previous, _)| previous == path));
        let path = new.next().expect("new slot has a package fingerprint");
        assert!(new.next().is_none());
        let original = fs::read(&path).unwrap();
        fs::write(&path, "invalid fingerprint").unwrap();
        damaged.push((path, original));
    }
    // Seeding the third slot returned the second slot and then the first.
    // The second is now the least recently used of the three.
    let (good, original) = &damaged[1];
    fs::write(good, original).unwrap();
    (peers[2].clone(), slot_ids[1].clone())
}

fn probe_case(case: &str, before: &str, after_probe: &str, fail_first: bool) -> ProbeRun {
    let scratch = Scratch::new(case);
    let root = scratch.path();
    let (reader, good_slot) = slots(root);
    // Git ignores this directory. Cargo still discovers targets in it.
    fs::create_dir_all(reader.join("src/bin")).unwrap();
    let status = Command::new("sh")
        .arg("-ec")
        .arg(before)
        .current_dir(&reader)
        .status()
        .unwrap();
    assert!(status.success());

    let real = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|dir| dir.join("cargo"))
        .find(|path| path.is_file())
        .expect("cargo on PATH");
    let bin = root.join("bin");
    fs::create_dir(&bin).unwrap();
    let wrapper = bin.join("cargo");
    fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nset -eu\n\
             case \"$1\" in\n\
               metadata)\n\
                 first=0\n\
                 [ -e \"$FIXTURE/probes\" ] || first=1\n\
                 echo metadata >> \"$FIXTURE/probes\"\n\
                 if [ \"$first\" = 1 ] && [ \"$FAIL_FIRST\" = 1 ]; then exit 47; fi ;;\n\
               -V)\n\
                 if [ -e \"$FIXTURE/probes\" ] && [ ! -e \"$FIXTURE/changed\" ]; then\n\
                   : > \"$FIXTURE/changed\"\n\
                   {after_probe}\n\
                 fi ;;\n\
             esac\n\
             exec '{}' \"$@\"\n",
            real.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
    let output = oxide_command(root, &reader)
        .env("FIXTURE", root)
        .env("FAIL_FIRST", if fail_first { "1" } else { "0" })
        .args(["check", "--offline", "--locked"])
        .output()
        .unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{stderr}");
    ProbeRun {
        stderr,
        good_slot,
        probes: fs::read_to_string(root.join("probes"))
            .unwrap()
            .lines()
            .count(),
    }
}

struct ProbeRun {
    stderr: String,
    good_slot: String,
    probes: usize,
}

impl ProbeRun {
    fn assert_slots(&self, reasons: &[&str], probes: usize, warm: bool) {
        let refusals: Vec<_> = self
            .stderr
            .lines()
            .filter(|line| line.contains("freshness gate refused another checkout's slot"))
            .collect();
        assert_eq!(refusals.len(), reasons.len(), "{}", self.stderr);
        for (line, reason) in refusals.iter().zip(reasons) {
            assert!(line.contains(reason), "{}", self.stderr);
        }
        assert_eq!(self.probes, probes, "{}", self.stderr);
        if warm {
            assert_eq!(
                summary_slot(&self.stderr),
                self.good_slot,
                "{}",
                self.stderr
            );
            assert!(
                self.stderr.contains("freshness gate refreshed"),
                "{}",
                self.stderr
            );
        } else {
            assert!(
                self.stderr
                    .contains(&format!(" · slot {} cold", summary_slot(&self.stderr))),
                "{}",
                self.stderr
            );
        }
    }
}

#[test]
fn metadata_is_shared_across_fully_compared_slots() {
    probe_case("metadata-reuse", ":", ":", false).assert_slots(
        &[BAD_FINGERPRINT, BAD_FINGERPRINT],
        1,
        true,
    );
}

#[test]
fn failed_metadata_is_read_again() {
    probe_case("metadata-failed", ":", ":", true).assert_slots(
        &["cargo metadata failed", BAD_FINGERPRINT],
        2,
        true,
    );
}

#[test]
fn workspace_member_manifest_change_invalidates_metadata() {
    probe_case(
        "metadata-manifest",
        ":",
        "echo '# changed' >> member/Cargo.toml",
        false,
    )
    .assert_slots(&[BAD_FINGERPRINT, BAD_FINGERPRINT], 2, true);
}

#[test]
fn lockfile_change_invalidates_metadata() {
    probe_case(
        "metadata-lock",
        ":",
        "echo '# changed' >> Cargo.lock",
        false,
    )
    .assert_slots(&[BAD_FINGERPRINT, BAD_FINGERPRINT], 2, true);
}

#[test]
fn effective_config_change_invalidates_metadata() {
    probe_case(
        "metadata-config",
        "mkdir .cargo; echo 'build.jobs=1' > .cargo/config.toml",
        "echo 'build.jobs=2' > .cargo/config.toml",
        false,
    )
    .assert_slots(&[BAD_FINGERPRINT, BAD_FINGERPRINT], 2, true);
}

#[test]
fn creating_a_cargo_home_config_invalidates_metadata() {
    probe_case(
        "metadata-home-config",
        "test ! -e ../cargo-home/config.toml",
        "echo 'build.jobs=1' > \"$CARGO_HOME/config.toml\"",
        false,
    )
    .assert_slots(&[BAD_FINGERPRINT, BAD_FINGERPRINT], 2, true);
}

#[test]
fn added_ignored_target_invalidates_metadata() {
    probe_case(
        "metadata-target-added",
        ":",
        "echo 'fn main() {}' > src/bin/extra.rs",
        false,
    )
    .assert_slots(&[BAD_FINGERPRINT, IGNORED_TARGET, IGNORED_TARGET], 2, false);
}

#[test]
fn removed_ignored_target_invalidates_metadata() {
    probe_case(
        "metadata-target-removed",
        "echo 'fn main() {}' > src/bin/extra.rs",
        "rm src/bin/extra.rs",
        false,
    )
    .assert_slots(&[IGNORED_TARGET, BAD_FINGERPRINT], 2, true);
}
