//! oxide#507: a leased command run from the Git root, where Cargo finds no
//! manifest, resolves the one workspace the root `AGENTS.md` block lists.
//! The cases run with a recording fake Cargo, in a Barge slot or through
//! the local leased path with a scratch pool, so they prove the front-door
//! resolution and the injected `--manifest-path` without a real build; the
//! resolution helper itself is unit tested in `guidance`.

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
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"{log}\"\nif [ \"$1\" = locate-project ]; then\n  prev=\"\"\n  for a in \"$@\"; do\n    if [ \"$prev\" = --manifest-path ]; then echo \"$a\"; exit 0; fi\n    prev=\"$a\"\n  done\n  echo \"error: could not find Cargo.toml\" >&2; exit 101\nfi\nexit 0\n",
                log = log.display()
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

    /// The local leased path: no Barge slot, so the runner opens a pool in
    /// the scratch root and asks the fake Cargo to locate the workspace.
    fn local_env(&self, cwd: &Path) -> Command {
        let mut command = base_private_env(self.scratch.path(), &self.bin, &self.pool);
        command
            .current_dir(cwd)
            .env("OXIDE_TASK_SCRATCH_ROOT", self.scratch.path())
            .env("OXIDE_POOL_CREATE", "1")
            .env("OXIDE_POOL_CAP", "512MiB");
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

    // Cargo's short `-m` is an explicit manifest too: no notice, no duplicate.
    fs::remove_file(&fixture.log).unwrap();
    let output = fixture
        .env()
        .args(["check", "-m", other.to_str().unwrap()])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(!stderr.contains("using workspace"), "{stderr}");
    assert!(
        fixture
            .recorded()
            .contains(&format!("check -m {}", other.display())),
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
fn local_leased_nextest_run_and_exec_resolve_the_implicit_workspace() {
    let fixture = Fixture::new("cli-papercuts-root-local");
    fs::write(fixture.repo.join("AGENTS.md"), block("rust")).unwrap();
    let manifest = fixture.repo.join("rust/Cargo.toml");

    // Local leased `nextest run`: the injected global `--manifest-path` must
    // not break verification classification, slot test-target sharing, or
    // the test-temp runner (review finding on the first head).
    let output = fixture
        .local_env(&fixture.repo)
        .args(["nextest", "run"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(
        stderr.contains("oxide: using workspace rust/ from AGENTS.md"),
        "{stderr}"
    );
    assert!(
        fixture.recorded().contains(&format!(
            "nextest --manifest-path {} run",
            manifest.display()
        )),
        "{}",
        fixture.recorded()
    );

    // Local leased `exec`: the tool keeps its arguments exactly; only the
    // lease identity comes from the implicit manifest.
    fs::remove_file(&fixture.log).unwrap();
    let output = fixture
        .local_env(&fixture.repo)
        .args(["exec", "--", "cargo", "check"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(
        stderr.contains("oxide: using workspace rust/ from AGENTS.md"),
        "{stderr}"
    );
    let recorded = fixture.recorded();
    assert!(
        recorded.lines().any(|line| line == "check"),
        "the tool invocation gained arguments: {recorded}"
    );
}

#[test]
fn several_covers_below_the_root_refuse_with_an_absolute_example() {
    let fixture = Fixture::new("cli-papercuts-root-many-below");
    fs::create_dir_all(fixture.repo.join("crates/app")).unwrap();
    let below = fixture.repo.join("docs");
    fs::create_dir_all(&below).unwrap();
    fs::write(fixture.repo.join("AGENTS.md"), block("crates/app rust")).unwrap();

    let output = fixture.local_env(&below).args(["check"]).output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(stderr.contains("crates/app"), "{stderr}");
    assert!(
        stderr.contains(&format!(
            "--manifest-path {}",
            fixture.repo.join("crates/app/Cargo.toml").display()
        )),
        "{stderr}"
    );
    assert!(!fixture.log.exists(), "Cargo ran despite the refusal");
    assert!(
        !fixture.pool.exists(),
        "a pool was created despite the refusal"
    );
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

/// oxide#524: the checkout-scoped `outputs` subcommands resolve the same
/// implicit workspace as a build, and accept `--manifest-path` after the verb.
#[test]
fn outputs_subcommands_use_the_implicit_workspace_and_accept_manifest_path() {
    let fixture = Fixture::new("cli-papercuts-outputs-implicit");
    fs::write(fixture.repo.join("AGENTS.md"), block("rust")).unwrap();
    let manifest = fixture.repo.join("rust/Cargo.toml");

    let status = fixture.env().args(["outputs", "status"]).output().unwrap();
    let stderr = String::from_utf8_lossy(&status.stderr);
    let stdout = String::from_utf8_lossy(&status.stdout);
    assert!(status.status.success(), "{stderr}");
    assert!(
        stderr.contains("oxide: using workspace rust/ from AGENTS.md"),
        "{stderr}"
    );
    assert!(
        stdout.contains(
            &fixture
                .repo
                .join("rust/.oxide-outputs/local")
                .display()
                .to_string()
        ),
        "{stdout}"
    );
    assert!(
        fixture.recorded().contains(&format!(
            "locate-project --workspace --message-format plain --manifest-path {}",
            manifest.display()
        )),
        "{}",
        fixture.recorded()
    );

    // An explicit `--manifest-path` is taken by the verb, not printed as usage,
    // and overrides the AGENTS.md list without the implicit-workspace notice.
    fs::remove_file(&fixture.log).unwrap();
    let explicit = fixture
        .env()
        .args(["outputs", "status", "--manifest-path", "rust/Cargo.toml"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&explicit.stderr);
    assert!(explicit.status.success(), "{stderr}");
    assert!(!stderr.contains("using workspace"), "{stderr}");
    assert!(
        fixture
            .recorded()
            .contains("--manifest-path rust/Cargo.toml"),
        "{}",
        fixture.recorded()
    );

    // The inline spelling is the same option.
    fs::remove_file(&fixture.log).unwrap();
    let inline = fixture
        .env()
        .args(["outputs", "plan", "--manifest-path=rust/Cargo.toml"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&inline.stderr);
    assert!(inline.status.success(), "{stderr}");
    assert!(!stderr.contains("using workspace"), "{stderr}");
    assert!(
        fixture
            .recorded()
            .contains("--manifest-path rust/Cargo.toml"),
        "{}",
        fixture.recorded()
    );
}

/// Several covered workspaces refuse every checkout-scoped `outputs` verb
/// before Cargo resolves a workspace or the pool is opened.
#[test]
fn outputs_subcommands_refuse_several_covers_before_cargo_or_pool() {
    let fixture = Fixture::new("cli-papercuts-outputs-many");
    fs::create_dir_all(fixture.repo.join("crates/app")).unwrap();
    fs::write(fixture.repo.join("crates/app/Cargo.toml"), "[workspace]\n").unwrap();
    fs::write(fixture.repo.join("AGENTS.md"), block("crates/app rust")).unwrap();

    for verb in ["status", "plan", "adopt", "detach", "cancel-reservation"] {
        let output = fixture.env().args(["outputs", verb]).output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{verb}: {stderr}");
        assert!(stderr.contains("crates/app, rust"), "{verb}: {stderr}");
        assert!(
            stderr.contains("--manifest-path crates/app/Cargo.toml"),
            "{verb}: {stderr}"
        );
        assert!(
            !fixture.log.exists(),
            "{verb} ran Cargo despite the refusal"
        );
        assert!(
            !fixture.pool.exists(),
            "{verb} created a pool despite the refusal"
        );
    }

    // An explicit manifest still resolves through the same refusal-free path.
    let explicit = fixture
        .env()
        .args(["outputs", "status", "--manifest-path", "rust/Cargo.toml"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&explicit.stderr);
    assert!(explicit.status.success(), "{stderr}");
    assert!(!stderr.contains("using workspace"), "{stderr}");
}
