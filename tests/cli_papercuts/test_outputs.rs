use super::{private_env, Scratch, OXIDE};
use std::fs;
use std::path::PathBuf;
use std::process::Command;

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

fn oxide_in(root: &std::path::Path, app: &std::path::Path, args: &[&str]) -> (String, String) {
    let rustup_home = std::env::var_os("RUSTUP_HOME").map_or_else(
        || PathBuf::from(std::env::var_os("HOME").expect("invoking HOME")).join(".rustup"),
        PathBuf::from,
    );
    let result = private_env(root, &root.join("bin"), &root.join("pool"))
        .current_dir(app)
        .env("RUSTUP_HOME", rustup_home)
        .env("RUSTUP_AUTO_INSTALL", "0")
        .env("OXIDE_POOL_CREATE", "1")
        .env("OXIDE_POOL_CAP", "128MiB")
        .env("OXIDE_MAX_ACTIVE", "1")
        .env("OXIDE_COMPILER_CACHE", "off")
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
