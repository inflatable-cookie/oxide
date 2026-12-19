//! Concurrent first use of a new pool: a second command waits for the creator's
//! complete directory or leaf, binding, record and initialization.

use super::{fake_cargo, private_env, Scratch};
use std::fs;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn wait_for(path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !path.exists() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {}",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(target_os = "macos")]
fn scratch_command(scratch: &Path, bin: &Path, pool: &Path, manifest: &Path) -> Command {
    let mut command = private_env(scratch, bin, pool);
    command
        .current_dir(manifest.parent().unwrap())
        .env("OXIDE_POOL_CREATE", "1")
        .env("OXIDE_TASK_SCRATCH_ROOT", scratch)
        .arg("check");
    command
}

fn internal_command(scratch: &Path, bin: &Path, pool: &Path, manifest: &Path) -> Command {
    let mut command = private_env(scratch, bin, pool);
    command
        .current_dir(manifest.parent().unwrap())
        .env_remove("OXIDE_SCRATCH_ROOT")
        .env("OXIDE_TEST_POOL_PATH_AS_INTERNAL", "1")
        .env("OXIDE_POOL_CREATE", "1")
        .env("OXIDE_TASK_SCRATCH_ROOT", scratch)
        .arg("check");
    command
}

fn spawn_with_stderr(
    mut command: Command,
    scratch: &Path,
    name: &str,
) -> (Child, std::path::PathBuf) {
    let stderr = scratch.join(name);
    let child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::from(fs::File::create(&stderr).unwrap()))
        .spawn()
        .unwrap();
    (child, stderr)
}

fn assert_still_running(child: &mut Child, stderr: &Path, phase: &str) {
    std::thread::sleep(Duration::from_millis(300));
    if let Some(status) = child.try_wait().unwrap() {
        panic!(
            "the second command exited during {phase} with {status}: {}",
            fs::read_to_string(stderr).unwrap_or_default()
        );
    }
}

fn setup(
    scratch: &Scratch,
    name: &str,
) -> (std::path::PathBuf, std::path::PathBuf, std::path::PathBuf) {
    let root = scratch.path();
    let app = root.join("app");
    let manifest = app.join("Cargo.toml");
    fs::create_dir_all(app.join("src")).unwrap();
    fs::write(
        &manifest,
        format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
    )
    .unwrap();
    fs::write(app.join("src/lib.rs"), "pub fn ok() {}\n").unwrap();
    let (bin, log) = fake_cargo(root, &manifest);
    (manifest, bin, log)
}

fn assert_both_reached_cargo(creator: Child, second: Child, stderr: &Path, log: &Path) {
    let creator_output = creator.wait_with_output().unwrap();
    let second_output = second.wait_with_output().unwrap();
    let creator_stderr = fs::read_to_string(stderr).unwrap_or_default();
    assert!(
        creator_output.status.success(),
        "creator failed: {creator_stderr}"
    );
    let second_stderr =
        fs::read_to_string(stderr.with_file_name("second.stderr")).unwrap_or_default();
    assert!(
        second_output.status.success(),
        "second failed: {second_stderr}"
    );
    assert_eq!(
        fs::read_to_string(log)
            .unwrap_or_default()
            .lines()
            .filter(|line| *line == "check")
            .count(),
        2,
        "both commands must reach Cargo: {:?}",
        fs::read_to_string(log)
    );
}

#[cfg(target_os = "macos")]
fn scratch_route_available(root: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    use std::path::Component;

    let mut parts = root.components();
    if parts.next() != Some(Component::RootDir)
        || parts.next().and_then(|part| part.as_os_str().to_str()) != Some("Volumes")
        || parts.next().is_none()
    {
        return false;
    }
    fs::metadata(root)
        .ok()
        .zip(fs::metadata("/Volumes").ok())
        .is_some_and(|(root, volumes)| root.dev() != volumes.dev())
}

#[cfg(target_os = "macos")]
#[test]
fn concurrent_scratch_first_creation_waits_after_the_leaf_and_binding() {
    let scratch = Scratch::new("scratch-concurrent");
    let root = scratch.path();
    if !scratch_route_available(root) {
        eprintln!("skipping scratch command-level test: test temp is on the boot volume");
        return;
    }
    let (manifest, bin, log) = setup(&scratch, "scratch-concurrent");
    let pool = root.join("pool");
    let gate = root.join("gate");
    fs::create_dir_all(&gate).unwrap();

    // The gate is injected only into the creator so the waiter cannot pause.
    let mut creator = scratch_command(root, &bin, &pool, &manifest);
    creator.env("OXIDE_TEST_SCRATCH_CREATE_GATE", &gate);
    let (creator, creator_stderr) = spawn_with_stderr(creator, root, "creator.stderr");
    wait_for(&gate.join("after-leaf.entered"));

    let second = scratch_command(root, &bin, &pool, &manifest);
    let (mut second, second_stderr) = spawn_with_stderr(second, root, "second.stderr");
    // The second command waits on the creator's account-state lock while the
    // leaf exists without a binding; it must not refuse scratch-binding-missing.
    assert_still_running(&mut second, &second_stderr, "the creator's leaf phase");

    fs::write(gate.join("after-leaf.release"), b"").unwrap();
    wait_for(&gate.join("after-binding.entered"));
    // The leaf now has its binding but no config or host record complete; the
    // waiter still cannot classify the prepared leaf as an abandoned refusal.
    assert_still_running(&mut second, &second_stderr, "the creator's binding phase");

    fs::write(gate.join("after-binding.release"), b"").unwrap();
    assert_both_reached_cargo(creator, second, &creator_stderr, &log);
    assert!(pool.join("config.json").is_file());
    assert!(pool.join("ledger.json").is_file());
}

#[test]
fn concurrent_internal_first_creation_waits_after_the_directory() {
    let scratch = Scratch::new("internal-concurrent");
    let root = scratch.path();
    let (manifest, bin, log) = setup(&scratch, "internal-concurrent");
    let pool = root.join("pool");
    let gate = root.join("gate");
    fs::create_dir_all(&gate).unwrap();

    let mut creator = internal_command(root, &bin, &pool, &manifest);
    creator.env("OXIDE_TEST_POOL_DIRECTORY_GATE", &gate);
    let (creator, creator_stderr) = spawn_with_stderr(creator, root, "creator.stderr");
    wait_for(&gate.join("after-directory.entered"));

    let second = internal_command(root, &bin, &pool, &manifest);
    let (mut second, second_stderr) = spawn_with_stderr(second, root, "second.stderr");
    // The creator's pool directory exists but has no config yet; the second
    // command must wait rather than inspect it as an unknown pool.
    assert_still_running(&mut second, &second_stderr, "the creator's directory phase");

    fs::write(gate.join("after-directory.release"), b"").unwrap();
    assert_both_reached_cargo(creator, second, &creator_stderr, &log);
    assert!(pool.join("config.json").is_file());
    assert!(pool.join("ledger.json").is_file());
}
