//! `oxide clean --slots` end to end: a dry run changes nothing, the real run
//! retires the checkout's only idle slot, and the target is left alone.

use super::{fake_cargo, private_env, Scratch};
use serde_json::Value;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Output;

fn setup_fake_project(root: &Path) -> PathBuf {
    let app = root.join("app");
    fs::create_dir_all(app.join("src")).unwrap();
    let manifest = app.join("Cargo.toml");
    fs::write(
        &manifest,
        "[package]\nname = \"clean-slots-app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[workspace]\n",
    )
    .unwrap();
    fs::write(app.join("src/lib.rs"), "pub fn ok() {}\n").unwrap();

    let (bin, _log) = fake_cargo(root, &manifest);
    let kache = bin.join("kache");
    fs::write(
        &kache,
        "#!/bin/sh\nif [ \"$1\" = daemon ] && [ \"$2\" = start ]; then exit 0; fi\nexec \"$@\"\n",
    )
    .unwrap();
    fs::set_permissions(&kache, fs::Permissions::from_mode(0o755)).unwrap();
    bin
}

fn run_oxide(root: &Path, bin: &Path, args: &[&str]) -> Output {
    run_oxide_from(root, &root.join("app"), bin, args)
}

fn run_oxide_from(root: &Path, cwd: &Path, bin: &Path, args: &[&str]) -> Output {
    private_env(root, bin, &root.join("pool"))
        .current_dir(cwd)
        .env("OXIDE_POOL_CREATE", "1")
        .env("OXIDE_POOL_CAP", "512MiB")
        .env("OXIDE_TASK_SCRATCH_ROOT", root)
        .args(args)
        .output()
        .unwrap()
}

/// The slot rows the pool's ledger holds.
fn ledger_slots(root: &Path) -> usize {
    let bytes = fs::read(root.join("pool/ledger.json")).unwrap();
    let ledger: Value = serde_json::from_slice(&bytes).unwrap();
    ledger["slots"].as_array().map_or(0, Vec::len)
}

#[test]
fn clean_slots_dry_run_changes_nothing_and_the_real_run_retires_the_only_slot() {
    let scratch = Scratch::new("clean-slots");
    let root = scratch.path();
    let bin = setup_fake_project(root);

    let built = run_oxide(root, &bin, &["build", "--release"]);
    assert!(
        built.status.success(),
        "{}",
        String::from_utf8_lossy(&built.stderr)
    );
    assert_eq!(ledger_slots(root), 1, "the build should leave one slot");
    // The target may be an owned link rather than a directory, so compare what
    // is there before and after instead of assuming its shape.
    let target = root.join("app/target");
    let target_before = fs::symlink_metadata(&target).is_ok();

    let dry = run_oxide(root, &bin, &["clean", "--slots", "--dry-run"]);
    let dry_stdout = String::from_utf8_lossy(&dry.stdout);
    assert!(
        dry.status.success(),
        "{}",
        String::from_utf8_lossy(&dry.stderr)
    );
    assert!(dry_stdout.contains("would retire slot"), "{dry_stdout}");
    assert_eq!(ledger_slots(root), 1, "a dry run removed a slot");

    let real = run_oxide(root, &bin, &["clean", "--slots"]);
    let real_stderr = String::from_utf8_lossy(&real.stderr);
    assert!(real.status.success(), "{real_stderr}");
    assert!(real_stderr.contains("retired 1 slot(s)"), "{real_stderr}");
    assert_eq!(ledger_slots(root), 0, "the slot was not retired");
    assert_eq!(
        fs::symlink_metadata(&target).is_ok(),
        target_before,
        "--slots must leave the target alone"
    );
}

/// A nested manifest, named from the checkout root, selects the same checkout
/// for the build and for `clean --slots`, so the slot the build left is the one
/// the clean retires. The fake Cargo answers with the manifest it is given.
#[test]
fn clean_slots_with_a_nested_manifest_retires_the_slot_that_build_left() {
    let scratch = Scratch::new("clean-slots-nested");
    let root = scratch.path();
    let app = root.join("repo/apps/app");
    fs::create_dir_all(app.join("src")).unwrap();
    let manifest = app.join("Cargo.toml");
    fs::write(
        &manifest,
        "[package]\nname = \"clean-slots-nested\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[workspace]\n",
    )
    .unwrap();
    fs::write(app.join("src/lib.rs"), "pub fn ok() {}\n").unwrap();
    let (bin, _log) = fake_cargo(root, &manifest);
    let kache = bin.join("kache");
    fs::write(
        &kache,
        "#!/bin/sh\nif [ \"$1\" = daemon ] && [ \"$2\" = start ]; then exit 0; fi\nexec \"$@\"\n",
    )
    .unwrap();
    fs::set_permissions(&kache, fs::Permissions::from_mode(0o755)).unwrap();

    // Every command names the nested manifest from the checkout root.
    let nested = |first: &[&'static str]| {
        let mut args = first.to_vec();
        args.extend(["--manifest-path", "repo/apps/app/Cargo.toml"]);
        args
    };
    let built = run_oxide_from(root, root, &bin, &nested(&["build", "--release"]));
    assert!(
        built.status.success(),
        "{}",
        String::from_utf8_lossy(&built.stderr)
    );
    assert_eq!(ledger_slots(root), 1, "the build should leave one slot");

    let dry = run_oxide_from(
        root,
        root,
        &bin,
        &nested(&["clean", "--slots", "--dry-run"]),
    );
    let dry_stdout = String::from_utf8_lossy(&dry.stdout);
    assert!(
        dry.status.success(),
        "{}",
        String::from_utf8_lossy(&dry.stderr)
    );
    assert!(dry_stdout.contains("would retire slot"), "{dry_stdout}");
    assert_eq!(ledger_slots(root), 1, "a dry run removed a slot");

    let real = run_oxide_from(root, root, &bin, &nested(&["clean", "--slots"]));
    let real_stderr = String::from_utf8_lossy(&real.stderr);
    assert!(real.status.success(), "{real_stderr}");
    assert!(real_stderr.contains("retired 1 slot(s)"), "{real_stderr}");
    assert_eq!(ledger_slots(root), 0, "the nested clean kept the slot");
}

#[test]
fn clean_slots_refuses_target_selection_flags_before_touching_anything() {
    let scratch = Scratch::new("clean-slots-refuse");
    let root = scratch.path();
    let bin = setup_fake_project(root);

    let refused = run_oxide(root, &bin, &["clean", "--slots", "-p", "clean-slots-app"]);
    assert!(!refused.status.success());
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(stderr.contains("--slots"), "{stderr}");
    assert!(!root.join("pool").exists(), "a refused flag created a pool");
}

/// oxide#520: from a Git root where Cargo finds no `Cargo.toml`, a build uses
/// the one workspace the root `AGENTS.md` block covers. `clean --slots` must
/// resolve that same checkout, so the slot the build left is the one it
/// retires. The fake Cargo answers `locate-project` only for a named
/// manifest, which is the counterfactual: before the fix the resolution had
/// no manifest to name and failed.
#[test]
fn clean_slots_retires_the_slot_an_implicit_workspace_build_left() {
    let scratch = Scratch::new("clean-slots-implicit");
    let root = scratch.path();
    let repo = root.join("repo");
    let app = repo.join("rust");
    fs::create_dir_all(app.join("src")).unwrap();
    let manifest = app.join("Cargo.toml");
    fs::write(
        &manifest,
        "[package]\nname = \"clean-slots-implicit\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[workspace]\n",
    )
    .unwrap();
    fs::write(app.join("src/lib.rs"), "pub fn ok() {}\n").unwrap();
    let git = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(&repo)
        .env_remove("GIT_DIR")
        .status()
        .unwrap();
    assert!(git.success(), "git init failed");
    fs::write(
        repo.join("AGENTS.md"),
        "<!-- oxide:begin -->\n<!-- oxide:workspaces: rust -->\n## Rust commands: use `oxide`\n<!-- oxide:end -->\n",
    )
    .unwrap();
    let (bin, log) = locate_project_fake_cargo(root);
    let kache = bin.join("kache");
    fs::write(
        &kache,
        "#!/bin/sh\nif [ \"$1\" = daemon ] && [ \"$2\" = start ]; then exit 0; fi\nexec \"$@\"\n",
    )
    .unwrap();
    fs::set_permissions(&kache, fs::Permissions::from_mode(0o755)).unwrap();
    let repo = fs::canonicalize(&repo).unwrap();
    let manifest = fs::canonicalize(&manifest).unwrap();

    let built = run_oxide_from(root, &repo, &bin, &["build", "--release"]);
    let built_stderr = String::from_utf8_lossy(&built.stderr);
    assert!(built.status.success(), "{built_stderr}");
    assert!(
        built_stderr.contains("oxide: using workspace rust/ from AGENTS.md"),
        "{built_stderr}"
    );
    assert_eq!(ledger_slots(root), 1, "the build should leave one slot");

    let dry = run_oxide_from(root, &repo, &bin, &["clean", "--slots", "--dry-run"]);
    let dry_stdout = String::from_utf8_lossy(&dry.stdout);
    let dry_stderr = String::from_utf8_lossy(&dry.stderr);
    assert!(dry.status.success(), "{dry_stderr}");
    assert!(
        dry_stderr.contains("oxide: using workspace rust/ from AGENTS.md"),
        "{dry_stderr}"
    );
    assert!(dry_stdout.contains("would retire slot"), "{dry_stdout}");
    assert_eq!(ledger_slots(root), 1, "a dry run removed a slot");

    let real = run_oxide_from(root, &repo, &bin, &["clean", "--slots"]);
    let real_stderr = String::from_utf8_lossy(&real.stderr);
    assert!(real.status.success(), "{real_stderr}");
    assert!(
        real_stderr.contains("oxide: using workspace rust/ from AGENTS.md"),
        "{real_stderr}"
    );
    assert!(real_stderr.contains("retired 1 slot(s)"), "{real_stderr}");
    assert_eq!(ledger_slots(root), 0, "the implicit slot was not retired");
    // Every workspace resolution named the covered manifest, including the
    // clean that had no `--manifest-path` of its own.
    let recorded = fs::read_to_string(&log).unwrap_or_default();
    for line in recorded
        .lines()
        .filter(|line| line.starts_with("locate-project"))
    {
        assert!(
            line.contains(&format!("--manifest-path {}", manifest.display())),
            "{line}"
        );
    }
    assert!(
        recorded.matches("locate-project").count() >= 3,
        "{recorded}"
    );
}

/// Several covered workspaces refuse `clean --slots` before the pool is
/// opened, naming them and an example flag, exactly as a build refuses.
#[test]
fn clean_slots_refuses_several_covered_workspaces_before_opening_the_pool() {
    let scratch = Scratch::new("clean-slots-implicit-many");
    let root = scratch.path();
    let repo = root.join("repo");
    for member in ["rust", "crates/app"] {
        fs::create_dir_all(repo.join(member).join("src")).unwrap();
        fs::write(
            repo.join(member).join("Cargo.toml"),
            "[package]\nname = \"many\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[workspace]\n",
        )
        .unwrap();
        fs::write(repo.join(member).join("src/lib.rs"), "pub fn ok() {}\n").unwrap();
    }
    let git = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(&repo)
        .env_remove("GIT_DIR")
        .status()
        .unwrap();
    assert!(git.success(), "git init failed");
    fs::write(
        repo.join("AGENTS.md"),
        "<!-- oxide:begin -->\n<!-- oxide:workspaces: crates/app rust -->\n## Rust commands: use `oxide`\n<!-- oxide:end -->\n",
    )
    .unwrap();
    let (bin, log) = locate_project_fake_cargo(root);
    let repo = fs::canonicalize(&repo).unwrap();

    let refused = run_oxide_from(root, &repo, &bin, &["clean", "--slots"]);
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(!refused.status.success(), "{stderr}");
    assert!(stderr.contains("crates/app, rust"), "{stderr}");
    assert!(
        stderr.contains("--manifest-path crates/app/Cargo.toml"),
        "{stderr}"
    );
    assert!(!root.join("pool").exists(), "a refusal created a pool");
    assert!(!log.exists(), "Cargo ran despite the refusal");
}

/// A recording fake Cargo that resolves the workspace only when it is given
/// `--manifest-path`, so a caller that named none fails as Cargo would in a
/// Git root holding no `Cargo.toml`.
fn locate_project_fake_cargo(root: &Path) -> (PathBuf, PathBuf) {
    let bin = root.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let log = root.join("cargo.log");
    let cargo = bin.join("cargo");
    fs::write(
        &cargo,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"{}\"\nif [ \"$1\" = locate-project ]; then\n  prev=\"\"\n  for a in \"$@\"; do\n    if [ \"$prev\" = --manifest-path ]; then echo \"$a\"; exit 0; fi\n    prev=\"$a\"\n  done\n  echo \"error: could not find `Cargo.toml` in the current directory or any parent directory\" >&2\n  exit 101\nfi\nexit 0\n",
            log.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&cargo, fs::Permissions::from_mode(0o755)).unwrap();
    (bin, log)
}
