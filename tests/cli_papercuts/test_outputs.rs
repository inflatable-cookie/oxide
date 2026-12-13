use super::{private_env, Scratch, OXIDE};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

#[test]
fn test_binary_survives_a_nested_build_of_the_same_checkout() {
    let rustup_home = std::env::var_os("RUSTUP_HOME").map_or_else(
        || PathBuf::from(std::env::var_os("HOME").expect("invoking HOME")).join(".rustup"),
        PathBuf::from,
    );
    let commands = Command::new("cargo").arg("--list").output().unwrap();
    assert!(commands.status.success(), "cargo --list failed");
    let has_nextest = String::from_utf8_lossy(&commands.stdout)
        .lines()
        .any(|line| line.split_whitespace().next() == Some("nextest"));

    for args in [&["test"][..], &["nextest", "run"]] {
        if args[0] == "nextest" && !has_nextest {
            continue;
        }
        let scratch = Scratch::new("test-outputs");
        let root = scratch.path();
        let app = root.join("app");
        fs::create_dir_all(app.join("src")).unwrap();
        fs::create_dir(app.join("tests")).unwrap();
        fs::write(
            app.join("Cargo.toml"),
            "[package]\nname = 'fixture'\nversion = '0.1.0'\nedition = '2021'\n[features]\npeer = []\n",
        )
        .unwrap();
        fs::write(
            app.join("src/main.rs"),
            r#"fn main() { println!("{}", if cfg!(feature = "peer") { "peer" } else { "test" }); }"#,
        )
        .unwrap();
        fs::write(
            app.join("tests/spawn.rs"),
            r#"
use std::process::Command;

fn stdout(command: &mut Command) -> Vec<u8> {
    let output = command.output().unwrap_or_else(|error| panic!("{command:?}: {error}"));
    assert!(output.status.success(), "{command:?}: {}", String::from_utf8_lossy(&output.stderr));
    output.stdout
}

#[test]
fn keeps_its_own_binary() {
    let binary = env!("CARGO_BIN_EXE_fixture");
    assert_eq!(stdout(&mut Command::new(binary)), b"test\n");
    stdout(Command::new(std::env::var_os("TEST_OXIDE").unwrap())
        .args(["build", "--offline", "--features", "peer"]));
    assert_eq!(stdout(&mut Command::new("target/debug/fixture")), b"peer\n");
    assert_eq!(stdout(&mut Command::new(binary)), b"test\n");
}
"#,
        )
        .unwrap();

        let result = private_env(root, &root.join("bin"), &root.join("pool"))
            .current_dir(&app)
            .env("RUSTUP_HOME", &rustup_home)
            .env("RUSTUP_AUTO_INSTALL", "0")
            .env("OXIDE_POOL_CREATE", "1")
            .env("OXIDE_POOL_CAP", "64MiB")
            .env("OXIDE_MAX_ACTIVE", "1")
            .env("OXIDE_COMPILER_CACHE", "off")
            .env("TEST_OXIDE", OXIDE)
            .arg(args[0])
            .args(["--admission-budget", "120s", "--execution-budget", "180s"])
            .args(&args[1..])
            .args(["--offline", "--test", "spawn"])
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{args:?}\n{}\n{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr),
        );
    }
}

/// A package whose integration test needs its own binary and one dependency
/// unit that a `build` and a `test` can share.
fn warm_reuse_app(root: &std::path::Path) -> PathBuf {
    let app = root.join("app");
    for dir in ["src", "tests", "dependency/src"] {
        fs::create_dir_all(app.join(dir)).unwrap();
    }
    fs::write(
        app.join("Cargo.toml"),
        "[package]\nname = 'fixture'\nversion = '0.1.0'\nedition = '2021'\n\
         [dependencies]\nwarm-dep = { path = 'dependency' }\n\
         [workspace]\nexclude = ['dependency']\n",
    )
    .unwrap();
    fs::write(
        app.join("dependency/Cargo.toml"),
        "[package]\nname = 'warm-dep'\nversion = '0.1.0'\nedition = '2021'\n",
    )
    .unwrap();
    fs::write(
        app.join("dependency/src/lib.rs"),
        "pub fn value() -> u8 { 1 }\n",
    )
    .unwrap();
    fs::write(
        app.join("src/lib.rs"),
        "pub fn value() -> u8 { warm_dep::value() }\n",
    )
    .unwrap();
    fs::write(
        app.join("src/main.rs"),
        "fn main() { println!(\"{}\", fixture::value()); }\n",
    )
    .unwrap();
    fs::write(
        app.join("tests/own_binary.rs"),
        r#"
#[test]
fn runs_the_binary_in_the_private_test_target() {
    let binary = env!("CARGO_BIN_EXE_fixture");
    assert!(binary.contains("/test-target/"), "{binary}");
    assert!(std::path::Path::new(binary).exists(), "{binary}");
    assert_eq!(fixture::value(), 1);
}
"#,
    )
    .unwrap();
    app
}

fn oxide_command(root: &Path, app: &Path) -> Command {
    let rustup_home = std::env::var_os("RUSTUP_HOME").map_or_else(
        || PathBuf::from(std::env::var_os("HOME").expect("invoking HOME")).join(".rustup"),
        PathBuf::from,
    );
    let mut command = private_env(root, &root.join("bin"), &root.join("pool"));
    command
        .current_dir(app)
        .env("RUSTUP_HOME", rustup_home)
        .env("RUSTUP_AUTO_INSTALL", "0")
        .env("OXIDE_POOL_CREATE", "1")
        .env("OXIDE_POOL_CAP", "128MiB")
        .env("OXIDE_MAX_ACTIVE", "1")
        .env("OXIDE_COMPILER_CACHE", "off");
    command
}

fn oxide_in(root: &Path, app: &Path, args: &[&str]) -> (String, String) {
    let result = oxide_command(root, app)
        .args(args)
        .args(["--offline"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&result.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&result.stderr).into_owned();
    assert!(result.status.success(), "{args:?}\n{stdout}\n{stderr}");
    (stdout, stderr)
}

/// The slot number in the closing summary line, such as `slot 3 warm`.
fn summary_slot(stderr: &str) -> &str {
    let line = stderr
        .lines()
        .find(|line| line.starts_with("oxide: ") && line.contains(" slot "))
        .unwrap_or_else(|| panic!("no summary line in: {stderr}"));
    line.split(" slot ")
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next())
        .unwrap()
}

fn slot_names(root: &std::path::Path) -> Vec<String> {
    let mut names = fs::read_dir(root.join("pool/payload/slots"))
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| !name.starts_with('.'))
        .collect::<Vec<_>>();
    names.sort();
    names
}

#[test]
fn test_after_build_reuses_the_warm_slot_and_its_dependency_units() {
    let scratch = Scratch::new("test-warm-reuse");
    let root = scratch.path();
    let app = warm_reuse_app(root);

    let (_, build) = oxide_in(root, &app, &["build"]);
    assert!(build.contains("Compiling warm-dep"), "{build}");
    let (_, test) = oxide_in(root, &app, &["test"]);

    assert_eq!(summary_slot(&test), summary_slot(&build), "{test}");
    assert_eq!(slot_names(root).len(), 1, "{:?}", slot_names(root));
    assert!(!test.contains("Compiling warm-dep"), "{test}");
    assert!(test.contains("Compiling fixture"), "{test}");
    assert!(test.contains("outputs: leased slot"), "{test}");
}

#[test]
fn test_after_a_build_of_test_units_keeps_its_own_slot() {
    let scratch = Scratch::new("test-warm-isolated");
    let root = scratch.path();
    let app = warm_reuse_app(root);

    // The checkout-target build bakes the shared checkout path into the
    // integration test. A leased test never reuses that unit.
    let (_, build) = oxide_in(root, &app, &["build", "--all-targets"]);
    let (_, test) = oxide_in(root, &app, &["test"]);

    assert_ne!(summary_slot(&test), summary_slot(&build), "{test}");
    assert_eq!(slot_names(root).len(), 2, "{:?}", slot_names(root));
    assert!(test.contains("Compiling warm-dep"), "{test}");
}

#[test]
fn concurrent_graphs_keep_their_slots_on_alternating_builds() {
    let scratch = Scratch::new("graph-affinity");
    let root = scratch.path();
    let app = root.join("app");
    for package in ["api", "jobs"] {
        let member = app.join(package);
        fs::create_dir_all(member.join("src")).unwrap();
        fs::write(
            member.join("Cargo.toml"),
            format!("[package]\nname = '{package}'\nversion = '0.1.0'\nedition = '2021'\n[features]\nfast = []\n"),
        )
        .unwrap();
        fs::write(member.join("src/main.rs"), "fn main() {}").unwrap();
    }
    fs::write(
        app.join("Cargo.toml"),
        "[workspace]\nmembers = ['api', 'jobs']\nresolver = '2'\n",
    )
    .unwrap();
    // The first Cargo is already compiling when the second leases its slot.
    // The build script holds it at a file handshake, with a finite fail-safe.
    fs::write(
        app.join("api/build.rs"),
        r#"
fn main() {
    let gate = std::path::PathBuf::from(std::env::var_os("GRAPH_GATE").unwrap());
    std::fs::write(gate.join("ready"), "").unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(45);
    while !gate.join("release").exists() {
        assert!(std::time::Instant::now() < deadline, "fixture release was never sent");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}
"#,
    )
    .unwrap();

    let api_args = ["build", "-p", "api", "-vFfast"];
    let jobs_args = ["build", "--package=jobs"];
    let start = |args: &[&str], log: &Path| {
        oxide_command(root, &app)
            .env("OXIDE_MAX_ACTIVE", "2")
            .env("GRAPH_GATE", root)
            .arg(args[0])
            .args(["--admission-budget", "40s", "--execution-budget", "55s"])
            .args(&args[1..])
            .arg("--offline")
            .stderr(Stdio::from(fs::File::create(log).unwrap()))
            .spawn()
            .unwrap()
    };
    let api_log = root.join("api.stderr");
    let jobs_log = root.join("jobs.stderr");
    let mut api = start(&api_args, &api_log);
    let ready = wait_for_graph_build(&mut api, &api_log, || root.join("ready").exists());
    let mut jobs = ready.then(|| start(&jobs_args, &jobs_log));
    let diagnosed = jobs.as_mut().is_some_and(|jobs| {
        wait_for_graph_build(jobs, &jobs_log, || {
            let log = fs::read_to_string(&jobs_log).unwrap_or_default();
            log.lines().any(|line| {
                line.contains("waiting on Cargo's artifact-directory lock in ")
                    && line.contains("held by pid ")
                    && line.contains("build -p api")
            })
        })
    });
    fs::write(root.join("release"), "").unwrap();
    let api_status = api.wait().unwrap();
    let jobs_status = jobs.map(|mut jobs| jobs.wait().unwrap());
    let cold_api = fs::read_to_string(&api_log).unwrap();
    assert!(api_status.success(), "{cold_api}");
    assert!(
        !cold_api.contains("waiting on Cargo's artifact-directory lock"),
        "{cold_api}"
    );
    let cold_jobs = fs::read_to_string(&jobs_log).unwrap_or_default();
    assert!(diagnosed, "{cold_api}\n{cold_jobs}");
    assert!(jobs_status.unwrap().success(), "{cold_jobs}");
    let api_slot = summary_slot(&cold_api);
    let jobs_slot = summary_slot(&cold_jobs);
    assert_ne!(api_slot, jobs_slot);

    let rerun = |args: &[&str], slot: &str| {
        let output = oxide_command(root, &app)
            .env("GRAPH_GATE", root)
            .args(args)
            .arg("--offline")
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stderr}");
        assert_eq!(summary_slot(&stderr), slot, "{stderr}");
    };
    for _ in 0..2 {
        rerun(&["build", "--package", "api", "--features=fast"], api_slot);
        rerun(&jobs_args, jobs_slot);
    }
    // With jobs used more recently, a first test still borrows the matching
    // plain build slot for api as permitted by the existing test-sharing key.
    rerun(&["test", "-papi", "--features", "fast"], api_slot);

    let status = oxide_command(root, &app)
        .args(["status", "--json"])
        .output()
        .unwrap();
    assert!(status.status.success());
    let json: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
    let slots = json["internal"]["slots"].as_array().unwrap();
    let graphs = |slot: &str| {
        slots.iter().find(|row| row["id"] == slot).unwrap()["graphs"]
            .as_array()
            .unwrap()
    };
    let api_graphs = graphs(api_slot);
    assert_eq!(api_graphs.len(), 2);
    assert_eq!(api_graphs[0]["class"], "test");
    assert_eq!(api_graphs[1]["class"], "build_run");
    for graph in api_graphs {
        assert_eq!(graph["packages"], serde_json::json!(["api"]));
        assert_eq!(graph["features"], serde_json::json!(["fast"]));
        assert_eq!(graph["fingerprint"].as_str().unwrap().len(), 64);
        assert!(graph["last_used_ms"].as_u64().unwrap() > 0);
    }
    assert_eq!(
        graphs(jobs_slot)[0]["packages"],
        serde_json::json!(["jobs"])
    );

    let status = oxide_command(root, &app).arg("status").output().unwrap();
    let text = String::from_utf8_lossy(&status.stdout);
    assert!(status.status.success(), "{text}");
    assert!(
        text.contains(r#"build/run, packages ["api"], features ["fast"], last used"#),
        "{text}"
    );
}

/// Return to the handshake's caller on failure so it can open the gate and
/// reap any Cargo and Oxide children before asserting.
fn wait_for_graph_build(child: &mut Child, log: &Path, ready: impl Fn() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(25);
    while !ready() {
        if child.try_wait().unwrap().is_some() || Instant::now() >= deadline {
            eprintln!("{}", fs::read_to_string(log).unwrap_or_default());
            return false;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    true
}
