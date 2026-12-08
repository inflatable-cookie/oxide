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
