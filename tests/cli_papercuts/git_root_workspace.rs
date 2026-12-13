//! oxide#507: a leased command run from the Git root, where Cargo finds no
//! manifest, resolves the one workspace the root `AGENTS.md` block lists.
//! These cases run in a Barge slot with a recording fake Cargo, so they
//! prove the front-door resolution and the injected `--manifest-path`
//! without a pool or a real build; the resolution helper itself is unit
//! tested in `guidance`.

use super::{private_env as base_private_env, Scratch};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env_remove("GIT_DIR")
        .status()
        .expect("git");
    assert!(status.success(), "git {args:?}");
}

fn block(covers: &str) -> String {
    format!(
        "<!-- oxide:begin -->\n<!-- oxide:workspaces: {covers} -->\n## Rust commands: use `oxide`\n\nCovers Cargo workspaces, relative to this file's folder.\n<!-- oxide:end -->\n"
    )
}

/// A Git checkout with a `rust/` workspace and a recording fake Cargo.
struct Fixture {
    scratch: Scratch,
    repo: PathBuf,
    bin: PathBuf,
    cache: PathBuf,
    pool: PathBuf,
    log: PathBuf,
}

impl Fixture {
    fn new(label: &str) -> Self {
        let scratch = Scratch::new(label);
        let root = scratch.path();
        let repo = root.join("repo");
        let bin = root.join("bin");
        let cache = root.join("cache");
        fs::create_dir_all(repo.join("rust")).unwrap();
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(&cache).unwrap();
        git(&repo, &["init", "-q"]);
        fs::write(repo.join("rust/Cargo.toml"), "[workspace]\n").unwrap();
        let log = root.join("cargo.log");
        let cargo = bin.join("cargo");
        fs::write(
            &cargo,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"{}\"\n",
                log.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&cargo, fs::Permissions::from_mode(0o755)).unwrap();
        let pool = root.join("absent-pool");
        let repo = fs::canonicalize(&repo).unwrap();
        Fixture {
            scratch,
            repo,
            bin,
            cache,
            pool,
            log,
        }
    }

    fn env(&self) -> Command {
        let mut command = base_private_env(self.scratch.path(), &self.bin, &self.pool);
        command
            .current_dir(&self.repo)
            .env("OXIDE_TASK_SCRATCH_ROOT", self.scratch.path())
            .env("BARGE_WORK_DIR", &self.repo)
            .env("BARGE_CACHE_DIR", &self.cache);
        command
    }

    fn recorded(&self) -> String {
        fs::read_to_string(&self.log).unwrap_or_default()
    }
}

#[test]
fn git_root_single_cover_becomes_the_implicit_manifest() {
    let fixture = Fixture::new("cli-papercuts-root-one");
    fs::write(fixture.repo.join("AGENTS.md"), block("rust")).unwrap();
    let manifest = fixture.repo.join("rust/Cargo.toml");

    let output = fixture.env().args(["check"]).output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(
        stderr.contains("oxide: using workspace rust/ from AGENTS.md"),
        "{stderr}"
    );
    assert!(
        fixture
            .recorded()
            .contains(&format!("check --manifest-path {}", manifest.display())),
        "{}",
        fixture.recorded()
    );

    // `nextest` takes the same implicit manifest, as a global option.
    fs::remove_file(&fixture.log).unwrap();
    let output = fixture.env().args(["nextest", "run"]).output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(
        fixture.recorded().contains(&format!(
            "nextest --manifest-path {} run",
            manifest.display()
        )),
        "{}",
        fixture.recorded()
    );
    assert!(!fixture.pool.exists());
}

#[test]
fn git_root_several_covers_refuse_and_name_the_flag() {
    let fixture = Fixture::new("cli-papercuts-root-many");
    fs::create_dir_all(fixture.repo.join("crates/app")).unwrap();
    fs::write(fixture.repo.join("AGENTS.md"), block("crates/app rust")).unwrap();

    let output = fixture.env().args(["check"]).output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(stderr.contains("crates/app"), "{stderr}");
    assert!(stderr.contains("rust"), "{stderr}");
    assert!(stderr.contains("--manifest-path"), "{stderr}");
    assert!(!fixture.log.exists(), "Cargo ran despite the refusal");
    assert!(!fixture.pool.exists());
}

#[test]
fn git_root_explicit_manifest_and_found_manifest_are_never_overridden() {
    let fixture = Fixture::new("cli-papercuts-root-explicit");
    fs::write(fixture.repo.join("AGENTS.md"), block("rust")).unwrap();
    let other = fixture.repo.join("other/Cargo.toml");
    fs::create_dir_all(other.parent().unwrap()).unwrap();
    fs::write(&other, "[workspace]\n").unwrap();

    let output = fixture
        .env()
        .args(["check", "--manifest-path", other.to_str().unwrap()])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(!stderr.contains("using workspace"), "{stderr}");
    assert!(
        fixture
            .recorded()
            .contains(&format!("--manifest-path {}", other.display())),
        "{}",
        fixture.recorded()
    );

    // A Cargo.toml at the root is what Cargo finds; the list is ignored.
    fs::remove_file(&fixture.log).unwrap();
    fs::write(fixture.repo.join("Cargo.toml"), "[workspace]\n").unwrap();
    let output = fixture.env().args(["check"]).output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(!stderr.contains("using workspace"), "{stderr}");
    assert!(
        !fixture.recorded().contains("--manifest-path"),
        "{}",
        fixture.recorded()
    );
    assert!(!fixture.pool.exists());
}

#[test]
fn git_root_without_a_block_keeps_the_plain_cargo_invocation() {
    let fixture = Fixture::new("cli-papercuts-root-none");
    let output = fixture.env().args(["check"]).output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(!stderr.contains("using workspace"), "{stderr}");
    assert_eq!(fixture.recorded().trim(), "check");
    assert!(!fixture.pool.exists());
}
