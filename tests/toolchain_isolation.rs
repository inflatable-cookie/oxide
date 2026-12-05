//! A private test HOME must not cause rustup to install another toolchain.

use std::fs;
use std::path::PathBuf;
use std::process::Command;

mod common;
use common::Scratch;

#[test]
fn private_home_uses_the_invoking_rustup_home() {
    // Capture before replacing HOME, including the explicit invocation value.
    let invoking_home = std::env::var_os("HOME").expect("invoking HOME");
    let rustup_home = std::env::var_os("RUSTUP_HOME")
        .filter(|value| !value.is_empty())
        .map_or_else(
            || PathBuf::from(invoking_home).join(".rustup"),
            PathBuf::from,
        );
    let rustup_home = fs::canonicalize(rustup_home).expect("installed RUSTUP_HOME");
    let scratch = Scratch::new("toolchain-isolation");
    let home = scratch.0.join("home");
    let cargo_home = scratch.0.join("cargo-home");
    fs::create_dir(&home).unwrap();
    fs::create_dir(&cargo_home).unwrap();
    let toolchain: toml::Value = toml::from_str(include_str!("../rust-toolchain.toml")).unwrap();
    let channel = toolchain["toolchain"]["channel"].as_str().unwrap();
    let status = Command::new("rustc")
        .arg("--version")
        .env("HOME", &home)
        .env("CARGO_HOME", &cargo_home)
        .env("RUSTUP_HOME", &rustup_home)
        .env("RUSTUP_TOOLCHAIN", channel)
        .env("RUSTUP_AUTO_INSTALL", "0")
        .status()
        .expect("run installed rustc");
    assert!(status.success());
    assert!(!home.join(".rustup").exists());
}
