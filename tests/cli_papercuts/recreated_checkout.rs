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
