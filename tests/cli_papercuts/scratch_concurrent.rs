//! Concurrent first use of a scratch pool: the losing command waits for the
//! creator's complete leaf, binding, record and pool initialization.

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

fn command(scratch: &Path, bin: &Path, pool: &Path, manifest: &Path) -> Command {
    let mut command = private_env(scratch, bin, pool);
    command
        .current_dir(manifest.parent().unwrap())
        .env("OXIDE_POOL_CREATE", "1")
        .env("OXIDE_TASK_SCRATCH_ROOT", scratch)
        .arg("check");
    command
}

fn spawn_with_stderr(
    scratch: &Path,
    bin: &Path,
    pool: &Path,
    manifest: &Path,
    name: &str,
) -> (Child, std::path::PathBuf) {
    let stderr = scratch.join(name);
    let child = command(scratch, bin, pool, manifest)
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

#[test]
fn concurrent_scratch_first_creation_waits_after_the_leaf_and_binding() {
    let scratch = Scratch::new("scratch-concurrent");
    let root = scratch.path();
    let app = root.join("app");
    let manifest = app.join("Cargo.toml");
    fs::create_dir_all(app.join("src")).unwrap();
    fs::write(
        &manifest,
        "[package]\nname = \"scratch-concurrent\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(app.join("src/lib.rs"), "pub fn ok() {}\n").unwrap();
    let (bin, log) = fake_cargo(root, &manifest);
    let pool = root.join("pool");
    let gate = root.join("gate");
    fs::create_dir_all(&gate).unwrap();

    // The gate is injected only into the creator so the waiter cannot pause.
    let creator_stderr = root.join("creator.stderr");
    let creator = command(root, &bin, &pool, &manifest)
        .env("OXIDE_TEST_SCRATCH_CREATE_GATE", &gate)
        .stdout(Stdio::piped())
        .stderr(Stdio::from(fs::File::create(&creator_stderr).unwrap()))
        .spawn()
        .unwrap();
    wait_for(&gate.join("after-leaf.entered"));

    let (mut second, second_stderr) =
        spawn_with_stderr(root, &bin, &pool, &manifest, "second.stderr");
    // The second command waits on the creator's account-state lock while the
    // leaf exists without a binding; it must not refuse scratch-binding-missing.
    assert_still_running(&mut second, &second_stderr, "the creator's leaf phase");

    fs::write(gate.join("after-leaf.release"), b"").unwrap();
    wait_for(&gate.join("after-binding.entered"));
    // The leaf now has its binding but no config or host record complete; the
    // waiter still cannot classify the prepared leaf as an abandoned refusal.
    assert_still_running(&mut second, &second_stderr, "the creator's binding phase");

    fs::write(gate.join("after-binding.release"), b"").unwrap();
    let second_output = second.wait_with_output().unwrap();
    let creator_output = creator.wait_with_output().unwrap();
    let second_stderr = fs::read_to_string(&second_stderr).unwrap_or_default();
    let creator_stderr = fs::read_to_string(&creator_stderr).unwrap_or_default();
    assert!(
        creator_output.status.success(),
        "creator failed: {creator_stderr}"
    );
    assert!(
        second_output.status.success(),
        "second failed: {second_stderr}"
    );
    assert_eq!(
        fs::read_to_string(&log)
            .unwrap_or_default()
            .lines()
            .filter(|line| *line == "check")
            .count(),
        2,
        "both commands must reach Cargo: {:?}",
        fs::read_to_string(&log)
    );
    assert!(pool.join("config.json").is_file());
    assert!(pool.join("ledger.json").is_file());
}
