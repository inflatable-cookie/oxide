use super::{private_env, Scratch, OXIDE};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const BIN_EXE_HELPER: &str = r#"
fn bin_exe(name: &str) -> std::path::PathBuf {
    for variable in [format!("NEXTEST_BIN_EXE_{name}"), format!("CARGO_BIN_EXE_{name}")] {
        if let Some(path) = std::env::var_os(&variable) {
            let path = std::path::PathBuf::from(path);
            assert!(path.is_file(), "binary path from `{variable}` does not exist: `{}`", path.display());
            return path;
        }
    }

    let test_executable = std::env::current_exe().expect("current test executable");
    let binary = test_executable
        .parent()
        .and_then(std::path::Path::parent)
        .map(|profile_directory| {
            profile_directory.join(format!("{name}{}", std::env::consts::EXE_SUFFIX))
        });
    match binary {
        Some(path) if path.is_file() => path,
        Some(path) => panic!("could not find binary `{name}`: tried `{}`", path.display()),
        None => panic!("could not find binary `{name}` from test executable `{}`", test_executable.display()),
    }
}
"#;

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
            format!(
                "{BIN_EXE_HELPER}\n{}",
                r#"
use std::process::Command;

fn stdout(command: &mut Command) -> Vec<u8> {
    let output = command.output().unwrap_or_else(|error| panic!("{command:?}: {error}"));
    assert!(output.status.success(), "{command:?}: {}", String::from_utf8_lossy(&output.stderr));
    output.stdout
}

#[test]
fn keeps_its_own_binary() {
    let binary = bin_exe("fixture");
    assert_eq!(stdout(&mut Command::new(&binary)), b"test\n");
    stdout(Command::new(std::env::var_os("TEST_OXIDE").unwrap())
        .args(["build", "--offline", "--features", "peer"]));
    assert_eq!(stdout(&mut Command::new("target/debug/fixture")), b"peer\n");
    assert_eq!(stdout(&mut Command::new(&binary)), b"test\n");
}
"#,
            ),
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
            .env("TEST_OXIDE", OXIDE.as_os_str())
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
pub(super) fn warm_reuse_app(root: &std::path::Path) -> PathBuf {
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
        format!(
            "{BIN_EXE_HELPER}\n{}",
            r#"
#[test]
fn runs_the_binary_in_the_private_test_target() {
    let binary = bin_exe("fixture");
    assert!(binary.to_string_lossy().contains("/test-target/"), "{}", binary.display());
    assert!(binary.is_file(), "{}", binary.display());
    assert_eq!(fixture::value(), 1);
}
"#,
        ),
    )
    .unwrap();
    app
}

pub(super) fn oxide_command(root: &Path, app: &Path) -> Command {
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

pub(super) fn oxide_in(root: &Path, app: &Path, args: &[&str]) -> (String, String) {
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
pub(super) fn summary_slot(stderr: &str) -> &str {
    let line = stderr
        .lines()
        .find(|line| line.starts_with("oxide: ") && line.contains(" · slot "))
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
fn workspace_test_prefers_a_newer_build_over_its_stale_exact_graph() {
    let scratch = Scratch::new("workspace-graph-recency");
    let root = scratch.path();
    let app = warm_reuse_app(root);
    let test_args = ["test", "--workspace", "--locked"];

    let (_, old_build) = oxide_in(root, &app, &["build", "-p", "fixture"]);
    let (_, old_test) = oxide_in(root, &app, &test_args);
    assert_eq!(summary_slot(&old_test), summary_slot(&old_build));

    fs::write(
        app.join("dependency/src/lib.rs"),
        "pub fn value() -> u8 { 1 } // updated dependency\n",
    )
    .unwrap();
    let (_, current) = oxide_in(root, &app, &["build", "--workspace", "--locked"]);
    // Distinct publishing selections have their own slots, even here where
    // `-p fixture` and `--workspace` happen to build the same packages.
    assert_ne!(summary_slot(&current), summary_slot(&old_test));
    assert!(current.contains("Compiling warm-dep"), "{current}");

    let (_, test) = oxide_in(root, &app, &test_args);
    assert_eq!(summary_slot(&test), summary_slot(&current), "{test}");
    assert!(!test.contains("Compiling warm-dep"), "{test}");
    let (_, repeat) = oxide_in(root, &app, &test_args);
    assert_eq!(summary_slot(&repeat), summary_slot(&current), "{repeat}");
    assert!(!repeat.contains("Compiling "), "{repeat}");
}

#[test]
fn checkout_publishing_test_cannot_take_the_leased_test_slot() {
    let scratch = Scratch::new("compile-only-test-slot");
    let root = scratch.path();
    let app = warm_reuse_app(root);
    let older = root.join("older");
    let git = |args: &[&str]| {
        let output = Command::new("git")
            .current_dir(&app)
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
    };
    fs::write(app.join(".gitignore"), "/target\n").unwrap();
    git(&["init", "-q"]);
    git(&["add", "."]);
    git(&["commit", "-qm", "fixture"]);
    git(&["worktree", "add", "--detach", older.to_str().unwrap()]);

    let (_, old_compile) = oxide_in(root, &older, &["test", "--workspace", "--no-run"]);
    let (_, run) = oxide_in(root, &app, &["test", "--workspace"]);
    let (_, compile) = oxide_in(root, &app, &["test", "--workspace", "--locked", "--no-run"]);
    assert_ne!(summary_slot(&compile), summary_slot(&run), "{compile}");
    assert_eq!(
        summary_slot(&compile),
        summary_slot(&old_compile),
        "{compile}"
    );
    assert!(
        compile.contains("from another checkout's build"),
        "{compile}"
    );
    assert!(compile.contains("Compiling warm-dep"), "{compile}");
}

#[test]
fn test_after_a_build_of_test_units_keeps_its_own_slot() {
    let scratch = Scratch::new("test-warm-isolated");
    let root = scratch.path();
    let app = warm_reuse_app(root);

    // `build --all-targets` keeps a slot of its own by contract.
    let (_, build) = oxide_in(root, &app, &["build", "--all-targets"]);
    let (_, test) = oxide_in(root, &app, &["test"]);

    assert_ne!(summary_slot(&test), summary_slot(&build), "{test}");
    assert_eq!(slot_names(root).len(), 2, "{:?}", slot_names(root));
    assert!(test.contains("Compiling warm-dep"), "{test}");
}

#[test]
fn checkout_build_waits_for_the_busy_slot_while_a_test_runs_in_its_own_slot() {
    let scratch = Scratch::new("busy-checkout-slot");
    let root = scratch.path();
    let app = warm_reuse_app(root);
    let gate = r#"
fn hold(name: &str) {
    let root = std::path::PathBuf::from(std::env::var_os("FIXTURE_GATE").unwrap());
    std::fs::write(root.join(format!("{name}.ready")), "").unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(80);
    while !root.join(format!("{name}.release")).exists() {
        assert!(std::time::Instant::now() < deadline, "{name} was never released");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}
"#;
    fs::write(
        app.join("build.rs"),
        format!(
            r#"{gate}
fn main() {{
    println!("cargo:rerun-if-env-changed=HOLD_FIXTURE_BUILD");
    if std::env::var_os("HOLD_FIXTURE_BUILD").is_some() {{ hold("build"); }}
}}"#
        ),
    )
    .unwrap();
    fs::write(
        app.join("tests/own_binary.rs"),
        format!(
            r#"{BIN_EXE_HELPER}
{gate}
#[test]
fn owns_test_binary() {{
    let binary = bin_exe("fixture");
    assert!(binary.to_string_lossy().contains("/test-target/"), "{{}}", binary.display());
    assert!(binary.is_file(), "{{}}", binary.display());
    hold("test");
}}"#,
        ),
    )
    .unwrap();

    let start = |args: &[&str], log: &Path, hold: bool| {
        let mut command = oxide_command(root, &app);
        if hold {
            command.env("HOLD_FIXTURE_BUILD", "1");
        }
        command
            .env("OXIDE_MAX_ACTIVE", "2")
            .env("FIXTURE_GATE", root)
            .arg(args[0])
            .args(["--admission-budget", "80s", "--execution-budget", "90s"])
            .args(&args[1..])
            .arg("--offline")
            .stderr(Stdio::from(fs::File::create(log).unwrap()))
            .spawn()
            .unwrap()
    };
    let build_log = root.join("build.stderr");
    let peer_log = root.join("peer.stderr");
    let test_log = root.join("test.stderr");
    let mut build = start(&["build", "--bin", "fixture"], &build_log, true);
    let build_ready =
        wait_for_fixture(&mut build, &build_log, || root.join("build.ready").exists());
    let mut peer = build_ready.then(|| start(&["build", "--bin", "fixture"], &peer_log, true));
    let peer_waiting = peer.as_mut().is_some_and(|peer| {
        wait_for_fixture(peer, &peer_log, || {
            fs::read_to_string(&peer_log)
                .unwrap_or_default()
                .contains("to finish publishing this checkout's artifacts")
        })
    });
    let build_slots = slot_names(root);
    let mut test = peer_waiting.then(|| start(&["test", "--test", "own_binary"], &test_log, false));
    let test_ready = test
        .as_mut()
        .is_some_and(|test| wait_for_fixture(test, &test_log, || root.join("test.ready").exists()));
    let concurrent_slots = slot_names(root);

    fs::write(root.join("build.release"), "").unwrap();
    let build_status = build.wait().unwrap();
    let peer_status = peer.map(|mut peer| peer.wait().unwrap());
    fs::write(root.join("test.release"), "").unwrap();
    let test_status = test.map(|mut test| test.wait().unwrap());
    let build = fs::read_to_string(build_log).unwrap();
    let peer = fs::read_to_string(peer_log).unwrap_or_default();
    let test = fs::read_to_string(test_log).unwrap_or_default();

    assert!(build_ready && build_status.success(), "{build}");
    assert!(peer_waiting && peer_status.unwrap().success(), "{peer}");
    assert!(test_ready && test_status.unwrap().success(), "{test}");
    assert_eq!(summary_slot(&peer), summary_slot(&build), "{peer}");
    assert!(!peer.contains("Compiling "), "{peer}");
    assert!(
        peer.contains(&format!("waiting for slot {} ", summary_slot(&build))),
        "{peer}"
    );
    assert_ne!(summary_slot(&test), summary_slot(&build), "{test}");
    assert_eq!(build_slots.len(), 1, "{build_slots:?}");
    assert_eq!(concurrent_slots.len(), 2, "{concurrent_slots:?}");
    assert_eq!(slot_names(root), concurrent_slots);
}

fn native_graph_workspace(root: &Path) -> PathBuf {
    let app = root.join("app");
    for package in ["api", "jobs"] {
        let member = app.join(package);
        fs::create_dir_all(member.join("src")).unwrap();
        fs::write(
            member.join("Cargo.toml"),
            format!("[package]\nname = '{package}'\nversion = '0.1.0'\nedition = '2021'\n[features]\nfast = []\n[dependencies]\nnative = {{ path = '../native' }}\n"),
        )
        .unwrap();
        fs::write(
            member.join("src/main.rs"),
            "fn main() { native::present(); }",
        )
        .unwrap();
    }
    fs::write(
        app.join("Cargo.toml"),
        "[workspace]\nmembers = ['api', 'jobs', 'native']\nresolver = '2'\n",
    )
    .unwrap();
    // Both graphs use the same Cargo unit for this dependency. Changing the C
    // flags dirties its build-script fingerprint without changing its unit hash.
    fs::create_dir_all(app.join("native/src")).unwrap();
    fs::write(
        app.join("native/Cargo.toml"),
        "[package]\nname = 'native'\nversion = '0.1.0'\nedition = '2021'\n",
    )
    .unwrap();
    fs::write(app.join("native/src/lib.rs"), "pub fn present() {}").unwrap();
    fs::write(
        app.join("native/fixture.c"),
        "int fixture(void) { return VALUE; }",
    )
    .unwrap();
    fs::write(
        app.join("native/build.rs"),
        r#"
fn main() {
    println!("cargo:rerun-if-changed=fixture.c");
    println!("cargo:rerun-if-env-changed=CFLAGS");
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    let status = std::process::Command::new("cc")
        .arg(std::env::var_os("CFLAGS").unwrap())
        .args(["-c", "fixture.c", "-o"])
        .arg(out.join("fixture.o"))
        .status()
        .unwrap();
    assert!(status.success());
}
"#,
    )
    .unwrap();
    app
}

fn native_graph_command(root: &Path, app: &Path, cflags: &str) -> Command {
    let mut command = oxide_command(root, app);
    command
        .env("CFLAGS", cflags)
        .env("CARGO_LOG", "cargo::core::compiler::fingerprint=info");
    command
}

#[test]
fn sequential_graphs_recover_warm_reuse_from_one_shared_slot() {
    let scratch = Scratch::new("shared-native-graphs");
    let root = scratch.path();
    let app = native_graph_workspace(root);
    let api = ["build", "-p", "api", "--features", "fast"];
    let jobs = ["build", "-p", "jobs"];
    let run = |args: &[&str], cflags: &str| {
        let output = native_graph_command(root, &app, cflags)
            .args(args)
            .args(["--offline", "-v"])
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stderr}");
        stderr.into_owned()
    };
    let first = run(&api, "-DVALUE=1");
    let slots = slot_names(root);
    assert_eq!(slots.len(), 1, "{slots:?}");

    // Populate the other graph in that same private fixture slot as the old
    // idle fallback would do. The released slot is local to this test.
    let build_dir = root
        .join("pool/payload/slots")
        .join(&slots[0])
        .join("build");
    let env = native_graph_command(root, &app, "-DVALUE=2");
    let seed = Command::new("cargo")
        .env_clear()
        .envs(
            env.get_envs()
                .filter_map(|(key, value)| Some((key, value?))),
        )
        .current_dir(&app)
        .env("CARGO_BUILD_BUILD_DIR", build_dir)
        .env("CARGO_TARGET_DIR", app.join("target"))
        .env("CARGO_PROFILE_DEV_DEBUG", "line-tables-only")
        .env("RUSTC_WRAPPER", "")
        .args(jobs)
        .args(["--offline", "-v"])
        .output()
        .unwrap();
    let seeded = String::from_utf8_lossy(&seed.stderr);
    assert!(seed.status.success(), "{seeded}");
    assert!(
        seeded.contains("the env variable CFLAGS changed"),
        "{seeded}"
    );

    let recovered_api = run(&api, "-DVALUE=1");
    let recovered_jobs = run(&jobs, "-DVALUE=2");
    for _ in 0..2 {
        for stderr in [run(&api, "-DVALUE=1"), run(&jobs, "-DVALUE=2")] {
            assert!(stderr.contains("Fresh native "), "{stderr}");
            assert!(!stderr.contains("Compiling "), "{stderr}");
        }
    }
    assert_eq!(summary_slot(&recovered_api), summary_slot(&first));
    assert_ne!(summary_slot(&recovered_jobs), summary_slot(&first));
    assert_eq!(slot_names(root).len(), 2);
}

#[test]
fn concurrent_graphs_keep_their_slots_on_alternating_builds() {
    let scratch = Scratch::new("graph-affinity");
    let root = scratch.path();
    let app = native_graph_workspace(root);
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
    let command = |cflags: &str| {
        let mut command = native_graph_command(root, &app, cflags);
        command.env("OXIDE_MAX_ACTIVE", "2").env("GRAPH_GATE", root);
        command
    };
    let start = |args: &[&str], log: &Path, cflags: &str| {
        command(cflags)
            .arg(args[0])
            .args(["--admission-budget", "60s", "--execution-budget", "70s"])
            .args(&args[1..])
            .arg("--offline")
            .stderr(Stdio::from(fs::File::create(log).unwrap()))
            .spawn()
            .unwrap()
    };
    let api_log = root.join("api.stderr");
    let jobs_log = root.join("jobs.stderr");
    let mut api = start(&api_args, &api_log, "-DVALUE=1");
    let ready = wait_for_fixture(&mut api, &api_log, || root.join("ready").exists());
    let mut jobs = ready.then(|| start(&jobs_args, &jobs_log, "-DVALUE=2"));
    let diagnosed = jobs.as_mut().is_some_and(|jobs| {
        wait_for_fixture(jobs, &jobs_log, || {
            let log = fs::read_to_string(&jobs_log).unwrap_or_default();
            // On the old policy jobs waits for this slot and reuses it as
            // soon as the gate opens. The fixed policy reaches Cargo's lock
            // with a second slot instead.
            log.lines().any(|line| {
                line.contains("to finish publishing this checkout's artifacts")
                    || (line.contains("waiting on Cargo's artifact-directory lock in ")
                        && line.contains("held by pid ")
                        && line.contains("build -p api"))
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
    let rerun = |args: &[&str], cflags: &str, slot: &str| {
        let output = command(cflags)
            .args(args)
            .args(["--offline", "-v"])
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stderr}");
        assert_eq!(summary_slot(&stderr), slot, "{stderr}");
        stderr.into_owned()
    };
    for _ in 0..2 {
        let api = rerun(
            &["build", "--package", "api", "--features=fast"],
            "-DVALUE=1",
            api_slot,
        );
        let jobs = rerun(&jobs_args, "-DVALUE=2", jobs_slot);
        for stderr in [api, jobs] {
            assert!(stderr.contains("Fresh native "), "{stderr}");
            assert!(!stderr.contains("Compiling "), "{stderr}");
        }
    }
    assert_ne!(api_slot, jobs_slot);
    assert!(
        !cold_jobs.contains("to finish publishing this checkout's artifacts"),
        "{cold_jobs}"
    );
    // With jobs used more recently, a first test still borrows the matching
    // plain build slot for api as permitted by the existing test-sharing key.
    rerun(
        &["test", "-papi", "--features", "fast"],
        "-DVALUE=1",
        api_slot,
    );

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
fn wait_for_fixture(child: &mut Child, log: &Path, ready: impl Fn() -> bool) -> bool {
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
