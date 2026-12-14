//! Exercise Oxide's test runner with real Cargo and nextest processes.
mod common;

use common::Scratch;
use std::fs;
use std::process::Command;

#[test]
fn cargo_and_nextest_restore_test_temp_after_building() {
    let commands = Command::new("cargo").arg("--list").output().unwrap();
    assert!(commands.status.success(), "cargo --list failed");
    let has_nextest = String::from_utf8_lossy(&commands.stdout)
        .lines()
        .any(|line| line.split_whitespace().next() == Some("nextest"));
    for mode in ["cargo", "doc", "nextest"] {
        if mode == "nextest" && !has_nextest {
            eprintln!("skipping nextest: cargo-nextest is not installed");
            continue;
        }
        let scratch = Scratch::new("test-temp-runner");
        let root = scratch.path();
        let build_temp = root.join("build-temp");
        let caller_temp = root.join("caller-temp");
        fs::create_dir(&build_temp).unwrap();
        fs::create_dir(&caller_temp).unwrap();
        fs::create_dir(root.join("src")).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = 'temp-fixture'\nversion = '0.1.0'\nedition = '2021'\n",
        )
        .unwrap();
        fs::write(root.join("build.rs"), r#"fn main() { assert_eq!(std::env::var_os("TMPDIR"), std::env::var_os("EXPECTED_BUILD_TEMP")); }"#).unwrap();
        fs::write(root.join("src/lib.rs"), r#"//! ```
//! assert_eq!(std::env::var_os("TMPDIR"), std::env::var_os("EXPECTED_TEST_TEMP"));
//! ```
#[test] fn check_temp() { for key in ["TMPDIR", "TMP", "TEMP"] { assert_eq!(std::env::var_os(key), std::env::var_os("EXPECTED_TEST_TEMP")); } }"#).unwrap();
        let rustc = Command::new("rustc").arg("-vV").output().unwrap();
        assert!(rustc.status.success());
        let output = String::from_utf8(rustc.stdout).unwrap();
        let host = output
            .lines()
            .find_map(|line| line.strip_prefix("host: "))
            .unwrap();
        let runner = format!(
            "{} __oxide_test_temp_runner",
            common::bin_exe("oxide").display()
        );
        let mut command = Command::new("cargo");
        command
            .current_dir(root)
            .env("TMPDIR", &build_temp)
            .env("TMP", &build_temp)
            .env("TEMP", &build_temp)
            .env("OXIDE_TEST_TEMP_TMPDIR", &caller_temp)
            .env("OXIDE_TEST_TEMP_TMP", &caller_temp)
            .env("OXIDE_TEST_TEMP_TEMP", &caller_temp)
            .env("EXPECTED_BUILD_TEMP", &build_temp)
            .env("EXPECTED_TEST_TEMP", &caller_temp)
            .env("CARGO_TARGET_DIR", root.join("target"))
            .env_remove("CARGO_BUILD_BUILD_DIR")
            .env(
                format!(
                    "CARGO_TARGET_{}_RUNNER",
                    host.replace('-', "_").to_ascii_uppercase()
                ),
                runner,
            );
        match mode {
            "nextest" => {
                command.args(["nextest", "run", "--lib"]);
            }
            "doc" => {
                command.args(["test", "--doc"]);
            }
            _ => {
                command.args(["test", "--lib"]);
            }
        }
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
