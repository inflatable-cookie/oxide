//! oxide#472: cross builds, their pre-lease readiness check and the
//! `oxide targets --json` query, against stub toolchains and tools.

use super::{private_env, Scratch};
use serde_json::{json, Value};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const HOST: &str = "aarch64-apple-darwin";
const LINUX: &str = "aarch64-unknown-linux-gnu";
const PINNED: &str = "1.100.0-aarch64-apple-darwin";
const DEFAULT: &str = "stable-aarch64-apple-darwin";

/// A `rustc` that selects a toolchain the way rustup does here: the pinned one
/// where a toolchain file is present, else the default. Only the default has
/// the Linux standard library.
const RUSTC: &str = r#"#!/bin/sh
if [ -f rust-toolchain.toml ]; then name=1.100.0-aarch64-apple-darwin; else name=stable-aarch64-apple-darwin; fi
root="$RUSTUP_HOME/toolchains/$name"
case "$1 $2" in
  "-vV ") printf 'rustc 1.100.0\nbinary: rustc\nhost: aarch64-apple-darwin\nrelease: 1.100.0\n' ;;
  "--print sysroot") echo "$root" ;;
  "--print target-libdir") echo "$root/lib/rustlib/$4/lib" ;;
  *) exit 1 ;;
esac
"#;

const CARGO: &str = r#"#!/bin/sh
case "$1" in
  locate-project) echo "$PWD/Cargo.toml" ;;
  -V) ;;
  *) printf '%s\n' "$*" >> "$FIXTURE/cargo.log"; env > "$FIXTURE/child.env" ;;
esac
"#;

struct Fixture {
    scratch: Scratch,
}

struct ReadOnlyDir(PathBuf);

impl ReadOnlyDir {
    fn new(path: &Path) -> Self {
        fs::set_permissions(path, fs::Permissions::from_mode(0o555)).unwrap();
        Self(path.to_owned())
    }
}

impl Drop for ReadOnlyDir {
    fn drop(&mut self) {
        let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
    }
}

impl Fixture {
    fn new() -> Self {
        let fixture = Self {
            scratch: Scratch::new("cli-papercuts"),
        };
        for directory in ["pinned", "default"] {
            let app = fixture.root().join(directory);
            fs::create_dir_all(&app).unwrap();
            fs::write(
                app.join("Cargo.toml"),
                "[package]\nname = 'app'\nversion = '0.1.0'\n",
            )
            .unwrap();
        }
        fs::write(
            fixture.root().join("pinned/rust-toolchain.toml"),
            "[toolchain]\nchannel = '1.100.0'\n",
        )
        .unwrap();
        fixture.standard_library(PINNED, HOST);
        fixture.standard_library(DEFAULT, HOST);
        fixture.standard_library(DEFAULT, LINUX);
        fs::create_dir_all(fixture.root().join("bin")).unwrap();
        fixture.stub("rustc", RUSTC);
        fixture.stub("cargo", CARGO);
        fixture.stub("zig", "#!/bin/sh\necho 0.17.1\n");
        fixture.stub("cargo-zigbuild", "#!/bin/sh\necho cargo-zigbuild 0.24.1\n");
        fixture
    }

    fn root(&self) -> &Path {
        self.scratch.path()
    }

    fn pool(&self) -> PathBuf {
        self.root().join("pool")
    }

    fn standard_library(&self, toolchain: &str, target: &str) {
        let lib = self
            .root()
            .join("rustup/toolchains")
            .join(toolchain)
            .join("lib/rustlib")
            .join(target)
            .join("lib");
        fs::create_dir_all(&lib).unwrap();
        fs::write(lib.join("libcore-0123.rlib"), "").unwrap();
    }

    fn stub(&self, name: &str, script: &str) {
        let path = self.root().join("bin").join(name);
        fs::write(&path, script).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// `oxide` in one of the two checkouts, seeing only the stub tools.
    fn oxide(&self, directory: &str, args: &[&str]) -> Command {
        let bin = self.root().join("bin");
        let mut command = private_env(self.root(), &bin, &self.pool());
        command
            .current_dir(self.root().join(directory))
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .env("RUSTUP_HOME", self.root().join("rustup"))
            .env("OXIDE_TASK_SCRATCH_ROOT", self.root())
            .env("FIXTURE", self.root())
            .args(args);
        command
    }

    fn assert_refused(&self, mut command: Command, expected: &[&str]) {
        let output = command.output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{stderr}");
        for text in expected {
            assert!(stderr.contains(text), "missing {text:?} in: {stderr}");
        }
        assert!(!self.pool().exists(), "a refusal created the pool");
        assert!(
            !self.root().join("cargo.log").exists(),
            "a refusal reached Cargo"
        );
    }

    fn targets(&self, directory: &str) -> Value {
        let output = succeed(self.oxide(directory, &["targets", "--json"]));
        serde_json::from_slice(&output.stdout).unwrap()
    }
}

fn succeed(mut command: Command) -> Output {
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

#[test]
fn glibc_arguments_are_refused_before_any_effect() {
    let fixture = Fixture::new();
    for (args, expected) in [
        (&["build", "--glibc", "2.35"][..], "needs --target"),
        (
            &["build", "--target", HOST, "--glibc", "2.35"],
            "needs a *-linux-gnu --target",
        ),
        (
            &["build", "--target", LINUX, "--glibc=latest"],
            "such as 2.35",
        ),
        (
            &["run", "--target", LINUX, "--glibc", "2.35"],
            "run it on a Linux host",
        ),
        (
            &["check", "--target", LINUX, "--glibc", "2.35"],
            "is for `oxide build`",
        ),
    ] {
        fixture.assert_refused(fixture.oxide("default", args), &[expected]);
    }
}

/// The E0463 case: the default toolchain has the target and the pinned one,
/// which this directory selects, does not.
#[test]
fn a_target_missing_from_the_pinned_toolchain_refuses_before_a_lease() {
    let fixture = Fixture::new();
    let fix = format!("rustup target add --toolchain {PINNED} {LINUX}");
    for args in [
        &["build", "--target", LINUX][..],
        &["build", "--release", "--target", LINUX, "--glibc", "2.35"],
    ] {
        fixture.assert_refused(fixture.oxide("pinned", args), &[&fix, "no slot was taken"]);
    }
    succeed(fixture.oxide("default", &["build", "--target", LINUX]));
    assert_eq!(
        fs::read_to_string(fixture.root().join("cargo.log")).unwrap(),
        format!("build --target {LINUX}\n")
    );
}

#[test]
fn missing_zig_tools_and_a_preset_linker_refuse_together() {
    let fixture = Fixture::new();
    let args = ["build", "--target", LINUX, "--glibc", "2.35"];
    let linker = "CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER";
    let mut command = fixture.oxide("default", &args);
    command.env(linker, "some-gcc");
    fixture.assert_refused(command, &[linker, "unset it"]);

    fs::remove_file(fixture.root().join("bin/zig")).unwrap();
    fixture.assert_refused(fixture.oxide("default", &args), &["zig is not on PATH"]);
    fs::remove_file(fixture.root().join("bin/cargo-zigbuild")).unwrap();
    fixture.assert_refused(
        fixture.oxide("default", &args),
        &[
            "zig is not on PATH",
            "cargo-zigbuild is not on PATH",
            "cargo install --locked cargo-zigbuild",
        ],
    );
    // A plain cross build needs neither tool.
    succeed(fixture.oxide("default", &["build", "--target", LINUX]));
}

#[test]
fn glibc_runs_zigbuild_in_its_own_slot_and_cache_partition() {
    let fixture = Fixture::new();
    fixture.stub("kache", "#!/bin/sh\nexit 0\n");
    let build = |glibc: Option<&str>| {
        let mut args = vec!["build", "--release", "--target", LINUX];
        if let Some(glibc) = glibc {
            args.extend(["--glibc", glibc]);
        }
        let mut command = fixture.oxide("default", &args);
        command.env("OXIDE_SLOT_KEY_DEBUG", "1");
        let output = succeed(command);
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        let key = stderr
            .lines()
            .find_map(|line| line.strip_prefix("oxide: slot key "))
            .unwrap_or_else(|| panic!("no slot key: {stderr}"));
        let key: Value = serde_json::from_str(key).unwrap();
        // Outputs and the key's target stay those of the plain triple.
        assert_eq!(key["target"], LINUX);
        let log = fs::read_to_string(fixture.root().join("cargo.log")).unwrap();
        let ran = log.lines().last().unwrap().to_owned();
        let env = super::environment_file(&fixture.root().join("child.env"));
        (key, ran, env)
    };

    let (plain, ran, env) = build(None);
    assert_eq!(ran, format!("build --target {LINUX} --release"));
    assert_eq!(plain["recipe"], "release");
    assert!(!env.contains_key("KACHE_KEY_SALT"));
    assert!(!env.contains_key("CARGO_ZIGBUILD_ZIG_COMMAND"));

    let (floor, ran, env) = build(Some("2.35"));
    assert_eq!(ran, format!("zigbuild --target {LINUX}.2.35 --release"));
    let identity = "zigbuild:glibc=2.35:zig=0.17.1:cargo-zigbuild=0.24.1";
    assert_eq!(floor["recipe"], format!("release:{identity}"));
    assert_eq!(env["KACHE_KEY_SALT"], identity);
    assert_eq!(
        env["CARGO_ZIGBUILD_ZIG_COMMAND"],
        fixture.root().join("bin/zig").to_str().unwrap()
    );
    assert!(env["CARGO_TARGET_DIR"].ends_with("default/target"));
    assert!(Path::new(&env["CARGO_ZIGBUILD_CACHE_DIR"]).is_dir());
    assert!(Path::new(&env["ZIG_GLOBAL_CACHE_DIR"]).is_dir());

    let (older, _, _) = build(Some("2.17"));
    fixture.stub("zig", "#!/bin/sh\necho 0.18.0\n");
    let (upgraded, _, _) = build(Some("2.35"));
    let keys = [&plain, &floor, &older, &upgraded].map(|key| key["compatibility"].to_string());
    for (index, key) in keys.iter().enumerate() {
        assert!(
            !keys[index + 1..].contains(key),
            "shared slot key: {keys:?}"
        );
    }
}

#[test]
fn glibc_uses_writable_slot_caches_with_a_read_only_home_cache() {
    let fixture = Fixture::new();
    let home_cache = fixture.root().join("home/.cache");
    fs::create_dir_all(&home_cache).unwrap();
    let _read_only = ReadOnlyDir::new(&home_cache);
    fixture.stub(
        "cargo",
        r#"#!/bin/sh
case "$1" in
  locate-project) echo "$PWD/Cargo.toml" ;;
  -V) ;;
  zigbuild) touch "$CARGO_ZIGBUILD_CACHE_DIR/probe" "$ZIG_GLOBAL_CACHE_DIR/probe" || exit 1 ;;
  *) exit 1 ;;
esac
"#,
    );
    let args = ["build", "--target", LINUX, "--glibc", "2.35"];
    succeed(fixture.oxide("default", &args));
    let cache = fixture.root().join("remote-cache");
    fs::create_dir(&cache).unwrap();
    let mut remote = fixture.oxide("default", &args);
    remote
        .env("BARGE_WORK_DIR", fixture.root().join("default"))
        .env("BARGE_CACHE_DIR", &cache);
    succeed(remote);
    assert!(cache
        .join("oxide-cross-cache/cargo-zigbuild/probe")
        .is_file());
    assert!(cache.join("oxide-cross-cache/zig/probe").is_file());
}

#[test]
fn remote_readiness_refuses_an_unwritable_cross_cache() {
    let fixture = Fixture::new();
    let cache = fixture.root().join("cache");
    fs::create_dir_all(cache.join("oxide-cross-cache")).unwrap();
    let blocked = cache.join("oxide-cross-cache/zig");
    fs::create_dir(&blocked).unwrap();
    let read_only = ReadOnlyDir::new(&blocked);
    let data = json!({
        "workspace": "", "paths": ["target/debug/app"],
        "args": ["--target", LINUX, "--glibc", "2.35", "--bin", "app"]
    })
    .to_string();
    let output = fixture
        .oxide(
            "default",
            &["__oxide-barge-build-prepare", &data, "cargo", "fetch"],
        )
        .env("BARGE_WORK_DIR", fixture.root().join("default"))
        .env("BARGE_CACHE_DIR", &cache)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(86), "{stderr}");
    assert!(
        stderr.contains("cannot write cross-build cache"),
        "{stderr}"
    );
    assert!(!fixture.root().join("cargo.log").exists());
    drop(read_only);
    let version = cache.join("oxide-cross-cache/cargo-zigbuild/cargo-zigbuild/0.24.1");
    let _read_only = ReadOnlyDir::new(&version);
    let output = fixture
        .oxide(
            "default",
            &["__oxide-barge-build-prepare", &data, "cargo", "fetch"],
        )
        .env("BARGE_WORK_DIR", fixture.root().join("default"))
        .env("BARGE_CACHE_DIR", &cache)
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(86),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!fixture.root().join("cargo.log").exists());
}

#[test]
fn targets_reports_an_unwritable_barge_cache() {
    let fixture = Fixture::new();
    let cache = fixture.root().join("cache");
    fs::create_dir(&cache).unwrap();
    let run = || {
        let mut command = fixture.oxide("default", &["targets", "--json"]);
        command
            .env("BARGE_WORK_DIR", fixture.root().join("default"))
            .env("BARGE_CACHE_DIR", &cache);
        serde_json::from_slice::<Value>(&succeed(command).stdout).unwrap()
    };
    let read_only = ReadOnlyDir::new(&cache);
    let report = run();
    assert_eq!(report["zigbuild"]["available"], false);
    assert_eq!(report["zigbuild"]["targets"], json!([]));
    assert_eq!(report["zigbuild"]["missing"][0]["tool"], "cache");
    assert!(report["zigbuild"]["missing"][0]["reason"]
        .as_str()
        .unwrap()
        .contains("cannot write cross-build cache"));
    drop(read_only);
    let report = run();
    assert_eq!(report["zigbuild"]["available"], true);
    assert_eq!(report["zigbuild"]["targets"], json!([LINUX]));
    assert_eq!(report["zigbuild"]["missing"], json!([]));
}

#[test]
fn exec_zigbuild_partitions_explicit_floors_and_bypasses_ambiguous_targets() {
    let fixture = Fixture::new();
    fixture.stub("kache", "#!/bin/sh\nexit 0\n");
    let run = |args: &[&str]| {
        let output = succeed(fixture.oxide("default", args));
        (
            super::environment_file(&fixture.root().join("child.env")),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    };
    let first_target = format!("{LINUX}.2.35");
    let second_target = format!("{LINUX}.2.17");
    let (first, _) = run(&[
        "exec",
        "--output",
        "debug",
        "--",
        "cargo",
        "zigbuild",
        "--target",
        &first_target,
    ]);
    let (second, _) = run(&[
        "exec",
        "--output",
        "debug",
        "--",
        "cargo",
        "zigbuild",
        "--target",
        &second_target,
    ]);
    assert_ne!(first["KACHE_KEY_SALT"], second["KACHE_KEY_SALT"]);
    assert_ne!(first["RUSTC_WRAPPER"], "");
    let (external, _) = run(&["zigbuild", "--target", &first_target]);
    assert_eq!(first["KACHE_KEY_SALT"], external["KACHE_KEY_SALT"]);
    fixture.stub("cargo-zigbuild", CARGO);
    let (direct, _) = run(&[
        "exec",
        "--output",
        "debug",
        "--",
        "cargo-zigbuild",
        "zigbuild",
        "--target",
        &first_target,
    ]);
    assert_eq!(first["KACHE_KEY_SALT"], direct["KACHE_KEY_SALT"]);
    for args in [
        vec!["zigbuild"],
        vec!["zigbuild", "--target", LINUX],
        vec![
            "zigbuild",
            "--config",
            "build.target='other'",
            "--target",
            &first_target,
        ],
        vec![
            "exec",
            "--output",
            "debug",
            "--",
            "cargo",
            "--config",
            "build.target='other'",
            "zigbuild",
            "--target",
            &first_target,
        ],
    ] {
        let (env, stderr) = run(&args);
        assert_eq!(env["RUSTC_WRAPPER"], "");
        assert!(stderr.contains("zigbuild target not explicit or ambiguous"));
    }
}

#[test]
fn barge_slot_zigbuild_uses_the_same_cache_policy() {
    let fixture = Fixture::new();
    fixture.stub("kache", "#!/bin/sh\nexit 0\n");
    for name in ["work", "cache", "shared"] {
        fs::create_dir_all(fixture.root().join(name)).unwrap();
    }
    let run = |target: Option<&str>| {
        let mut cmd = fixture.oxide("default", &["exec", "--", "cargo", "zigbuild"]);
        cmd.env("BARGE_WORK_DIR", fixture.root().join("work"))
            .env("BARGE_CACHE_DIR", fixture.root().join("cache"))
            .env("BARGE_SHARED_CACHE_DIR", fixture.root().join("shared"));
        if let Some(target) = target {
            cmd.args(["--target", target]);
        }
        succeed(cmd);
        super::environment_file(&fixture.root().join("child.env"))
    };
    let first = run(Some(&format!("{LINUX}.2.35")));
    let second = run(Some(&format!("{LINUX}.2.17")));
    assert_ne!(first["KACHE_KEY_SALT"], second["KACHE_KEY_SALT"]);
    assert_ne!(first["RUSTC_WRAPPER"], "");
    assert_eq!(run(None)["RUSTC_WRAPPER"], "");
}

#[test]
fn targets_reports_this_directorys_toolchain_without_a_pool() {
    let fixture = Fixture::new();
    let sysroot = |name: &str| fixture.root().join("rustup/toolchains").join(name);
    let ready = fixture.targets("default");
    let tool = |name: &str, version: &str| json!({"path": fixture.root().join("bin").join(name), "version": version});
    assert_eq!(
        ready,
        json!({
            "schema": "oxide.targets/1",
            "toolchain": {
                "name": DEFAULT,
                "release": "1.100.0",
                "host": HOST,
                "sysroot": sysroot(DEFAULT),
            },
            "targets": [HOST, LINUX],
            "zigbuild": {
                "available": true,
                "zig": tool("zig", "0.17.1"),
                "cargo_zigbuild": tool("cargo-zigbuild", "0.24.1"),
                "targets": [LINUX],
                "missing": [],
            },
        })
    );
    let pinned = fixture.targets("pinned");
    assert_eq!(pinned["toolchain"]["name"], PINNED);
    assert_eq!(pinned["targets"], json!([HOST]));
    assert_eq!(pinned["zigbuild"]["targets"], json!([]));

    fs::remove_file(fixture.root().join("bin/zig")).unwrap();
    let missing = fixture.targets("default");
    assert_eq!(missing["zigbuild"]["available"], false);
    assert_eq!(missing["zigbuild"]["zig"], Value::Null);
    assert_eq!(missing["zigbuild"]["targets"], json!([]));
    assert_eq!(missing["zigbuild"]["missing"][0]["tool"], "zig");
    assert_eq!(missing["targets"], json!([HOST, LINUX]));

    fixture.assert_refused(
        fixture.oxide("default", &["targets"]),
        &["usage: oxide targets --json"],
    );
    assert!(
        !fixture.root().join("home/Library").exists(),
        "inspection touched the private home"
    );
}

#[test]
fn help_drops_the_glibc_option_before_asking_cargo() {
    let fixture = Fixture::new();
    succeed(fixture.oxide("default", &["build", "--glibc", "2.35", "--help"]));
    assert_eq!(
        fs::read_to_string(fixture.root().join("cargo.log")).unwrap(),
        "build --help\n"
    );
}

#[test]
fn remote_prepare_checks_the_synced_toolchain_before_cargo_fetch() {
    let fixture = Fixture::new();
    let cache = fixture.root().join("cache");
    fs::create_dir(&cache).unwrap();
    let data = json!({
        "workspace": "",
        "paths": [format!("target/{LINUX}/release/app")],
        "args": ["--target", LINUX, "--release", "--glibc", "2.35", "--bin", "app"]
    })
    .to_string();
    let prepare = |workspace: &str| {
        let mut command = fixture.oxide(
            workspace,
            &[
                "__oxide-barge-build-prepare",
                &data,
                "cargo",
                "fetch",
                "--locked",
            ],
        );
        command
            .env("BARGE_WORK_DIR", fixture.root().join(workspace))
            .env("BARGE_CACHE_DIR", &cache);
        command
    };

    let refused = prepare("pinned").output().unwrap();
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert_eq!(refused.status.code(), Some(86), "{stderr}");
    assert!(
        stderr.contains(&format!("rustup target add --toolchain {PINNED} {LINUX}")),
        "{stderr}"
    );
    assert!(!fixture.root().join("cargo.log").exists());
    assert!(!fixture.pool().exists());

    succeed(prepare("default"));
    assert_eq!(
        fs::read_to_string(fixture.root().join("cargo.log")).unwrap(),
        "fetch --locked\n"
    );
    assert!(!fixture.pool().exists());
}

#[test]
fn remote_prepare_refuses_a_machine_config_that_changes_the_inferred_target() {
    let fixture = Fixture::new();
    let cache = fixture.root().join("cache");
    let shared = fixture.root().join("shared");
    fs::create_dir(&cache).unwrap();
    fs::create_dir_all(shared.join("cargo")).unwrap();
    fs::write(
        shared.join("cargo/config.toml"),
        format!("[build]\ntarget = {LINUX:?}\n"),
    )
    .unwrap();
    let data = json!({
        "workspace": "",
        "paths": ["target/debug/app"],
        "args": ["--bin", "app"],
        "inferred_target": "native"
    })
    .to_string();
    let output = fixture
        .oxide(
            "default",
            &["__oxide-barge-build-prepare", &data, "cargo", "fetch"],
        )
        .env("BARGE_WORK_DIR", fixture.root().join("default"))
        .env("BARGE_CACHE_DIR", &cache)
        .env("BARGE_SHARED_CACHE_DIR", &shared)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(86), "{stderr}");
    assert!(stderr.contains("sets build.target"), "{stderr}");
    assert!(stderr.contains("--target explicitly"), "{stderr}");
    assert!(!fixture.root().join("cargo.log").exists());
    assert!(!fixture.pool().exists());
}
