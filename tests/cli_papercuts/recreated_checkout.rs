use super::{
    checkout_id, created_pool, fake_cargo, private_env, registration_at_with_uuid, tree_snapshot,
    Scratch,
};
use barge::Os;
use oxide_storage::storage::{reserve_floor, AreaConfig, OxideOs, Storage};
use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;
use std::process::{Command, Output};

fn git(dir: &Path, args: &[&str]) {
    let result = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap();
    assert_success(&result);
}

fn assert_success(result: &Output) {
    assert!(
        result.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
}

fn build_unconverted(root: &Path, app: &Path, pool: &Path) -> Output {
    let output = private_env(root, root, pool)
        .current_dir(app)
        .env("OXIDE_TASK_SCRATCH_ROOT", root)
        .env("OXIDE_COMPILER_CACHE", "off")
        .env("OXIDE_POOL_CAP", "64MiB")
        .args(["build", "--offline"])
        .output()
        .unwrap();
    assert_success(&output);
    output
}

#[test]
fn oversized_unignored_target_warns_when_the_gate_is_off() {
    let scratch = Scratch::new("freshness-unignored-target");
    let root = scratch.path();
    let repo = root.join("repo");
    let app = root.join("app");
    let pool = root.join("pool");
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(
        repo.join("Cargo.toml"),
        "[package]\nname = 'app'\nversion = '0.1.0'\nedition = '2021'\n",
    )
    .unwrap();
    let original = "fn main() { println!(\"original\"); }";
    let replacement = "fn main() { println!(\"replacement\"); }";
    fs::write(repo.join("src/main.rs"), original).unwrap();
    git(&repo, &["init", "-q"]);
    git(&repo, &["config", "user.name", "Test"]);
    git(&repo, &["config", "user.email", "test@example.invalid"]);
    git(&repo, &["config", "core.excludesFile", "/dev/null"]);
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "original"]);
    let app_path = app.to_str().unwrap();
    git(&repo, &["worktree", "add", "--detach", "-q", app_path]);
    // Model a local target that accumulated enough generated files to
    // exceed the snapshot's changed-path limit.
    let generated = app.join("target/generated");
    fs::create_dir_all(&generated).unwrap();
    for n in 0..4097 {
        fs::File::create(generated.join(n.to_string())).unwrap();
    }
    let build = || build_unconverted(root, &app, &pool);
    let binary_output = || {
        let output = Command::new(app.join("target/debug/app")).output().unwrap();
        assert_success(&output);
        output.stdout
    };
    let first = build();
    let stderr = String::from_utf8_lossy(&first.stderr);
    assert_eq!(stderr.matches("freshness gate off:").count(), 1, "{stderr}");
    assert!(stderr.contains("more than 4096 changed files"), "{stderr}");
    assert!(
        stderr.contains("`/target`") && stderr.contains("oxide clean --slots"),
        "{stderr}"
    );
    assert_eq!(binary_output(), b"original\n");
    let second = build();
    let stderr = String::from_utf8_lossy(&second.stderr);
    assert!(
        stderr.contains(" warm ") && !stderr.contains("freshness gate off:"),
        "{stderr}"
    );
    assert_eq!(binary_output(), b"original\n");

    git(&repo, &["worktree", "remove", "--force", app_path]);
    fs::write(repo.join("src/main.rs"), replacement).unwrap();
    git(&repo, &["commit", "-qam", "replacement"]);
    git(&repo, &["worktree", "add", "--detach", "-q", app_path]);
    assert_success(
        &Command::new("touch")
            .args(["-t", "202001010000"])
            .arg(app.join("src/main.rs"))
            .output()
            .unwrap(),
    );
    let rebuilt = build();
    let stderr = String::from_utf8_lossy(&rebuilt.stderr);
    if fs::metadata(&app).unwrap().created().is_ok() {
        assert!(
            binary_output() == b"replacement\n" || stderr.contains("freshness gate off:"),
            "stale output with no warning for the recreated checkout: {stderr}",
        );
    }
}

#[test]
fn checkout_without_git_builds_and_reuses_its_affine_slot() {
    let scratch = Scratch::new("freshness-no-git");
    let root = scratch.path();
    let app = root.join("app");
    let pool = root.join("pool");
    fs::create_dir_all(app.join("src")).unwrap();
    fs::write(
        app.join("Cargo.toml"),
        "[package]\nname = 'app'\nversion = '0.1.0'\nedition = '2021'\n",
    )
    .unwrap();
    fs::write(app.join("src/main.rs"), "fn main() {}").unwrap();
    let build = || build_unconverted(root, &app, &pool);
    let first = build();
    assert!(app.join("target/debug/app").is_file());
    let stderr = String::from_utf8_lossy(&first.stderr);
    assert!(
        stderr.contains("freshness gate off: git rev-parse failed"),
        "{stderr}"
    );

    let warm = build();
    let stderr = String::from_utf8_lossy(&warm.stderr);
    assert!(
        stderr.contains(" warm ") && !stderr.contains("freshness gate off:"),
        "{stderr}"
    );

    // Older Oxide wrote the same affine origin without a notice marker.
    let affinity = pool.join("oxide-managed/affinity");
    let record = fs::read_dir(affinity).unwrap().next().unwrap().unwrap();
    fs::remove_file(record.path().join("freshness-notice-v1.json")).unwrap();
    let legacy = build();
    let stderr = String::from_utf8_lossy(&legacy.stderr);
    assert!(
        stderr.contains(" warm ") && stderr.contains("freshness gate off:"),
        "{stderr}"
    );
}

fn register_offline_volume(control: &Path, fixture: &Path) {
    let mount = fixture.join("offline-volume");
    fs::create_dir(&mount).unwrap();
    let uuid = OxideOs.volume_identity(&mount).unwrap().unwrap();
    registration_at_with_uuid(control, &mount, &uuid);
    let state = control.join("removable/oxide-managed");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&state)
        .unwrap();
    Storage::open(&state)
        .unwrap()
        .declare(
            &AreaConfig::new("pool", &mount, "pool")
                .uuid(Some(uuid))
                .folder("oxide-pool/slots")
                .soft_cap_bytes(Some(1 << 30))
                .reserve_bytes(1)
                .floor_bytes(reserve_floor(1)),
        )
        .unwrap();
    fs::rename(&mount, fixture.join("unmounted-volume")).unwrap();
}

#[test]
fn recreated_worktree_builds_into_a_fresh_root() {
    let scratch = Scratch::new("recreated-checkout");
    let root = scratch.path().canonicalize().unwrap();
    let repo = root.join("repo");
    let app = root.join("app");
    let pool = root.join("pool");
    fs::create_dir_all(repo.join("src")).unwrap();
    if fs::metadata(&repo).unwrap().created().is_err() {
        return; // Oxide keeps legacy path-based behaviour on these filesystems.
    }
    fs::write(
        repo.join("Cargo.toml"),
        "[package]\nname = 'app'\nversion = '0.1.0'\nedition = '2021'\n",
    )
    .unwrap();
    fs::write(repo.join(".gitignore"), "/target/\n/.oxide-outputs/\n").unwrap();
    fs::write(
        repo.join("src/main.rs"),
        "fn main() { println!(\"original\"); }",
    )
    .unwrap();
    git(&repo, &["init", "-q"]);
    git(&repo, &["add", "."]);
    git(
        &repo,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-qm",
            "original",
        ],
    );
    let app_path = app.to_str().unwrap();
    git(&repo, &["worktree", "add", "--detach", "-q", app_path]);
    let (fake_bin, _) = fake_cargo(&root, &app.join("Cargo.toml"));
    created_pool(&scratch, &fake_bin, &app.join("Cargo.toml"), &pool);
    let control = pool.join("oxide-managed");
    register_offline_volume(&control, &root);
    let oxide = |args: &[&str]| {
        let mut command = private_env(&root, &root.join("no-fake-bin"), &pool);
        command
            .current_dir(&app)
            .env("OXIDE_TASK_SCRATCH_ROOT", &root)
            .env("OXIDE_COMPILER_CACHE", "off")
            .env("OXIDE_POOL_CAP", "32MiB")
            .args(args)
            .output()
            .unwrap()
    };
    let build = || oxide(&["build", "--offline"]);
    let binary = app.join("target/debug/app");
    let debug = app.join("target/debug");
    assert_success(&oxide(&["outputs", "adopt"]));
    assert_success(&build());
    assert_eq!(
        Command::new(&binary).output().unwrap().stdout,
        b"original\n"
    );
    let original_debug = fs::read_link(&debug).unwrap();
    let original_root = original_debug.parent().unwrap();

    // The compatibility path accepts an old receipt and republishes to its
    // existing root. The new commit of that link captures directory evidence.
    let receipt = control
        .join("outputs")
        .join(format!("{}.json", checkout_id(&app)));
    let mut legacy: serde_json::Value =
        serde_json::from_slice(&fs::read(&receipt).unwrap()).unwrap();
    assert_eq!(legacy["version"], "oxide.outputs.transition/4");
    assert!(legacy
        .as_object_mut()
        .unwrap()
        .remove("checkout_directory")
        .is_some());
    legacy["version"] = "oxide.outputs.transition/3".into();
    fs::write(&receipt, serde_json::to_vec(&legacy).unwrap()).unwrap();
    for _ in 0..2 {
        fs::remove_dir_all(app.join("target")).unwrap();
        assert_success(&build());
        assert_eq!(fs::read_link(&debug).unwrap(), original_debug);
    }
    let upgraded: serde_json::Value = serde_json::from_slice(&fs::read(&receipt).unwrap()).unwrap();
    assert_eq!(upgraded["version"], "oxide.outputs.transition/4");
    assert!(upgraded["checkout_directory"].is_object());

    // Retain the first checkout's owned area in a backup, then restore it in
    // the replacement worktree. That leaves a readable old root at the exact
    // path its receipt and marker name, as with external outputs.
    let area = app.join(".oxide-outputs");
    let backup = root.join("backup");
    fs::rename(&area, &backup).unwrap();
    git(&repo, &["worktree", "remove", "--force", app_path]);
    fs::write(
        repo.join("src/main.rs"),
        "compile_error!(\"replacement does not compile\");",
    )
    .unwrap();
    git(
        &repo,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-qam",
            "broken",
        ],
    );
    git(&repo, &["worktree", "add", "--detach", "-q", app_path]);
    fs::rename(&backup, &area).unwrap();
    let old_contents = tree_snapshot(original_root);

    let failed = build();
    let stderr = String::from_utf8_lossy(&failed.stderr);
    assert!(
        !failed.status.success() && stderr.contains("replacement does not compile"),
        "{stderr}"
    );
    assert!(!binary.exists());
    let fresh_debug = fs::read_link(&debug).unwrap();
    assert_ne!(fresh_debug, original_debug);
    assert_eq!(tree_snapshot(original_root), old_contents);

    fs::write(
        app.join("src/main.rs"),
        "fn main() { println!(\"replacement\"); }",
    )
    .unwrap();
    assert_success(&build());
    assert_eq!(fs::read_link(&debug).unwrap(), fresh_debug);
    assert_eq!(
        Command::new(&binary).output().unwrap().stdout,
        b"replacement\n"
    );
    assert_eq!(tree_snapshot(original_root), old_contents);

    let receipt_before = fs::read(&receipt).unwrap();
    let fresh_root = fresh_debug.parent().unwrap();
    let plan = oxide(&["outputs", "plan"]);
    assert_success(&plan);
    let plan: serde_json::Value = serde_json::from_slice(&plan.stdout).unwrap();
    assert_eq!(plan["action"], "noop", "{plan}");
    assert_eq!(
        plan["proposed_fallback_root"]["root"],
        fresh_root.to_str().unwrap()
    );
    let status = oxide(&["outputs", "status"]);
    assert_success(&status);
    let status = String::from_utf8_lossy(&status.stdout);
    let selected = format!(
        "outputs: local fallback root {} (present, selected)",
        fresh_root.display()
    );
    assert!(status.lines().any(|line| line == selected), "{status}");
    assert_eq!(fs::read(&receipt).unwrap(), receipt_before);
}
