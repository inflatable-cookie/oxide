//! Process-boundary regressions for stripping SDK and search-path variables
//! leaked by Apple's developer-tool launchers (`/usr/bin/python3`,
//! `/usr/bin/git`) on macOS (oxide#541).

#[cfg(target_os = "macos")]
use super::OXIDE;
use super::{environment_file, private_env, Scratch};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};

const CLT_SDKROOT: &str = "/Library/Developer/CommandLineTools/SDKs/MacOSX.sdk";
const XCODE_MANPATH: &str = concat!(
    "/Library/Developer/CommandLineTools/SDKs/MacOSX.sdk/usr/share/man:",
    "/Applications/Xcode.app/Contents/Developer/Platforms/MacOSX.platform/usr/share/man:",
    "/Applications/Xcode.app/Contents/Developer/usr/share/man:",
    "/Applications/Xcode.app/Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr/share/man:"
);

fn recording_fixture(root: &Path) {
    fs::create_dir_all(root.join("app")).unwrap();
    fs::create_dir_all(root.join("bin")).unwrap();
    fs::write(
        root.join("app/Cargo.toml"),
        "[package]\nname = \"launcher-env-test\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    let cargo = root.join("bin/cargo");
    fs::write(
        &cargo,
        "#!/bin/sh\ncase \"$1\" in\n  locate-project) echo \"$PWD/Cargo.toml\";;\n  check) env > \"$RECORD\";;\nesac\n",
    )
    .unwrap();
    fs::set_permissions(cargo, fs::Permissions::from_mode(0o755)).unwrap();
}

fn clean_oxide_command(root: &Path) -> Command {
    let mut cmd = private_env(root, &root.join("bin"), &root.join("pool"));
    cmd.current_dir(root.join("app"))
        .env("OXIDE_COMPILER_CACHE", "off")
        .env("OXIDE_TASK_SCRATCH_ROOT", root)
        .env("TMPDIR", root.parent().unwrap())
        .env("RECORD", root.join("record"))
        .env_remove("SDKROOT")
        .env_remove("CPATH")
        .env_remove("LIBRARY_PATH")
        .env_remove("MANPATH")
        .env_remove("DEVELOPER_DIR");
    cmd
}

fn run_ok(cmd: &mut Command) -> Output {
    let output = cmd.output().unwrap();
    assert!(
        output.status.success(),
        "command failed ({:?}):\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

#[cfg(target_os = "macos")]
fn executable_exists(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(target_os = "macos")]
#[test]
fn strips_variables_leaked_by_apple_python3_and_restores_preexisting_values() {
    let python3 = Path::new("/usr/bin/python3");
    if !executable_exists(python3) {
        eprintln!("skipping /usr/bin/python3 launcher test: /usr/bin/python3 absent");
        return;
    }

    let scratch = Scratch::new("apple-py");
    let root = scratch.path();
    recording_fixture(root);

    let base = clean_oxide_command(root);
    let mut cmd = Command::new(python3);
    cmd.env_clear();
    for (k, v) in base.get_envs() {
        if let Some(v) = v {
            cmd.env(k, v);
        }
    }
    cmd.current_dir(root.join("app"))
        .args([
            "-c",
            "import os, subprocess, sys; assert os.environ.get('SDKROOT') == '/Library/Developer/CommandLineTools/SDKs/MacOSX.sdk', os.environ.get('SDKROOT'); sys.exit(subprocess.call(sys.argv[1:]))",
        ])
        .arg(OXIDE.as_os_str())
        .arg("check");
    run_ok(&mut cmd);

    let log = environment_file(&root.join("record"));
    for name in ["SDKROOT", "CPATH", "LIBRARY_PATH", "MANPATH"] {
        assert!(
            !log.contains_key(name),
            "leaked {name} should be stripped from Cargo env, got {:?}",
            log.get(name)
        );
    }

    // With pre-existing CPATH, LIBRARY_PATH and MANPATH, Oxide removes the
    // leaked SDKROOT and restores the caller's original search paths.
    let mut cmd = Command::new(python3);
    cmd.env_clear();
    for (k, v) in base.get_envs() {
        if let Some(v) = v {
            cmd.env(k, v);
        }
    }
    cmd.current_dir(root.join("app"))
        .env("CPATH", "/opt/homebrew/include")
        .env("LIBRARY_PATH", "/opt/homebrew/lib")
        .env("MANPATH", "/opt/homebrew/share/man:")
        .args([
            "-c",
            "import os, subprocess, sys; assert os.environ.get('SDKROOT') == '/Library/Developer/CommandLineTools/SDKs/MacOSX.sdk'; sys.exit(subprocess.call(sys.argv[1:]))",
        ])
        .arg(OXIDE.as_os_str())
        .arg("check");
    run_ok(&mut cmd);

    let log = environment_file(&root.join("record"));
    assert!(!log.contains_key("SDKROOT"));
    assert_eq!(
        log.get("CPATH").map(String::as_str),
        Some("/opt/homebrew/include")
    );
    assert_eq!(
        log.get("LIBRARY_PATH").map(String::as_str),
        Some("/opt/homebrew/lib")
    );
    assert_eq!(
        log.get("MANPATH").map(String::as_str),
        Some("/opt/homebrew/share/man:")
    );
}

#[cfg(target_os = "macos")]
#[test]
fn strips_variables_leaked_by_apple_git_alias() {
    let git = Path::new("/usr/bin/git");
    if !executable_exists(git) {
        eprintln!("skipping /usr/bin/git launcher test: /usr/bin/git absent");
        return;
    }

    let scratch = Scratch::new("apple-git");
    let root = scratch.path();
    recording_fixture(root);

    let base = clean_oxide_command(root);
    let mut cmd = Command::new(git);
    cmd.env_clear();
    for (k, v) in base.get_envs() {
        if let Some(v) = v {
            cmd.env(k, v);
        }
    }
    cmd.current_dir(root.join("app"))
        .env("OXIDE_BIN", OXIDE.as_os_str())
        .args(["-c", "alias.run=!\"$OXIDE_BIN\" check", "run"]);
    run_ok(&mut cmd);

    let log = environment_file(&root.join("record"));
    for name in ["SDKROOT", "CPATH", "LIBRARY_PATH", "MANPATH"] {
        assert!(
            !log.contains_key(name),
            "leaked {name} from /usr/bin/git should be stripped, got {:?}",
            log.get(name)
        );
    }
}

#[cfg(target_os = "macos")]
#[test]
fn preserves_deliberate_sdkroot_partly_matching_sets_and_developer_dir() {
    let scratch = Scratch::new("apple-keep");
    let root = scratch.path();
    recording_fixture(root);

    // 1. Deliberate SDKROOT with the exact same CLT value.
    run_ok(
        clean_oxide_command(root)
            .arg("check")
            .env("SDKROOT", CLT_SDKROOT),
    );
    let log = environment_file(&root.join("record"));
    assert_eq!(log.get("SDKROOT").map(String::as_str), Some(CLT_SDKROOT));

    // 2. Deliberate SDKROOT with a different value even alongside launcher vars.
    let custom_sdk = "/Applications/Xcode.app/Contents/Developer/Platforms/MacOSX.platform/Developer/SDKs/MacOSX.sdk";
    run_ok(
        clean_oxide_command(root)
            .arg("check")
            .env("SDKROOT", custom_sdk)
            .env("CPATH", "/usr/local/include")
            .env("LIBRARY_PATH", "/usr/local/lib")
            .env("MANPATH", XCODE_MANPATH),
    );
    let log = environment_file(&root.join("record"));
    assert_eq!(log.get("SDKROOT").map(String::as_str), Some(custom_sdk));
    assert_eq!(
        log.get("CPATH").map(String::as_str),
        Some("/usr/local/include")
    );

    // 3. Partly matching set (missing MANPATH).
    run_ok(
        clean_oxide_command(root)
            .arg("check")
            .env("SDKROOT", CLT_SDKROOT)
            .env("CPATH", "/usr/local/include")
            .env("LIBRARY_PATH", "/usr/local/lib"),
    );
    let log = environment_file(&root.join("record"));
    assert_eq!(log.get("SDKROOT").map(String::as_str), Some(CLT_SDKROOT));
    assert_eq!(
        log.get("CPATH").map(String::as_str),
        Some("/usr/local/include")
    );
    assert_eq!(
        log.get("LIBRARY_PATH").map(String::as_str),
        Some("/usr/local/lib")
    );

    // 4. DEVELOPER_DIR set alongside the full launcher quartet.
    let dev_dir = "/Library/Developer/CommandLineTools";
    run_ok(
        clean_oxide_command(root)
            .arg("check")
            .env("DEVELOPER_DIR", dev_dir)
            .env("SDKROOT", CLT_SDKROOT)
            .env("CPATH", "/usr/local/include")
            .env("LIBRARY_PATH", "/usr/local/lib")
            .env("MANPATH", XCODE_MANPATH),
    );
    let log = environment_file(&root.join("record"));
    assert_eq!(log.get("DEVELOPER_DIR").map(String::as_str), Some(dev_dir));
    assert_eq!(log.get("SDKROOT").map(String::as_str), Some(CLT_SDKROOT));
    assert_eq!(
        log.get("CPATH").map(String::as_str),
        Some("/usr/local/include")
    );
    assert_eq!(
        log.get("LIBRARY_PATH").map(String::as_str),
        Some("/usr/local/lib")
    );
    assert_eq!(log.get("MANPATH").map(String::as_str), Some(XCODE_MANPATH));
}

#[cfg(target_os = "macos")]
#[test]
fn strips_leaked_quartet_for_exec_tool_but_not_oxide_run_program() {
    let scratch = Scratch::new("apple-exec");
    let root = scratch.path();
    recording_fixture(root);

    // `oxide exec` injects RUSTC_WRAPPER for Cargo-wrapping tools, so it
    // strips the leaked launcher quartet too.
    run_ok(
        clean_oxide_command(root)
            .args(["exec", "--", "/bin/sh", "-c", "env > \"$RECORD\""])
            .env("SDKROOT", CLT_SDKROOT)
            .env("CPATH", "/usr/local/include")
            .env("LIBRARY_PATH", "/usr/local/lib")
            .env("MANPATH", XCODE_MANPATH),
    );
    let log = environment_file(&root.join("record"));
    for name in ["SDKROOT", "CPATH", "LIBRARY_PATH", "MANPATH"] {
        assert!(
            !log.contains_key(name),
            "oxide exec should strip leaked {name}, got {:?}",
            log.get(name)
        );
    }

    // `oxide run` strips the leaked quartet for its Cargo build phase, while
    // leaving the compiled program's own inherited environment untouched.
    let bin = root.join("app/target/debug/demo");
    fs::create_dir_all(bin.parent().unwrap()).unwrap();
    fs::write(&bin, "#!/bin/sh\nenv > \"$PROG_RECORD\"\n").unwrap();
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();

    let cargo = root.join("bin/cargo");
    fs::write(
        &cargo,
        format!(
            "#!/bin/sh\ncase \"$1\" in\n  locate-project) echo \"$PWD/Cargo.toml\";;\n  build)\n    env > \"$RECORD\"\n    printf '%s\\n' '{{\"reason\":\"compiler-artifact\",\"package_id\":\"demo 0.1.0\",\"manifest_path\":\"{}/app/Cargo.toml\",\"target\":{{\"name\":\"demo\",\"kind\":[\"bin\"]}},\"executable\":\"{}\"}}'\n    ;;\nesac\n",
            root.display(),
            bin.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&cargo, fs::Permissions::from_mode(0o755)).unwrap();

    run_ok(
        clean_oxide_command(root)
            .args(["run", "--bin", "demo"])
            .env("PROG_RECORD", root.join("prog.record"))
            .env("SDKROOT", CLT_SDKROOT)
            .env("CPATH", "/usr/local/include")
            .env("LIBRARY_PATH", "/usr/local/lib")
            .env("MANPATH", XCODE_MANPATH),
    );

    let build_log = environment_file(&root.join("record"));
    assert!(
        !build_log.contains_key("SDKROOT"),
        "oxide run build phase should strip leaked SDKROOT"
    );

    let prog_log = environment_file(&root.join("prog.record"));
    assert_eq!(
        prog_log.get("SDKROOT").map(String::as_str),
        Some(CLT_SDKROOT),
        "oxide run executed program must keep its inherited environment"
    );
}

#[cfg(not(target_os = "macos"))]
#[test]
fn non_macos_never_strips_apple_launcher_variables() {
    let scratch = Scratch::new("non-macos-sdk");
    let root = scratch.path();
    recording_fixture(root);

    run_ok(
        clean_oxide_command(root)
            .arg("check")
            .env("SDKROOT", CLT_SDKROOT)
            .env("CPATH", "/usr/local/include")
            .env("LIBRARY_PATH", "/usr/local/lib")
            .env("MANPATH", XCODE_MANPATH),
    );
    let log = environment_file(&root.join("record"));
    assert_eq!(log.get("SDKROOT").map(String::as_str), Some(CLT_SDKROOT));
    assert_eq!(
        log.get("CPATH").map(String::as_str),
        Some("/usr/local/include")
    );
    assert_eq!(
        log.get("LIBRARY_PATH").map(String::as_str),
        Some("/usr/local/lib")
    );
    assert_eq!(log.get("MANPATH").map(String::as_str), Some(XCODE_MANPATH));
}
