//! Post-build summary verbosity and stderr colour integration tests.

use super::{fake_cargo, private_env, Scratch};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Output;

fn setup_fake_project(root: &Path) -> std::path::PathBuf {
    let app = root.join("app");
    fs::create_dir_all(app.join("src")).unwrap();
    let manifest = app.join("Cargo.toml");
    fs::write(
        &manifest,
        "[package]\nname = \"summary-app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[workspace]\n",
    )
    .unwrap();
    fs::write(app.join("src/lib.rs"), "pub fn ok() {}\n").unwrap();

    let (bin, _log) = fake_cargo(root, &manifest);
    let kache = bin.join("kache");
    fs::write(
        &kache,
        "#!/bin/sh\nif [ \"$1\" = daemon ] && [ \"$2\" = start ]; then exit 0; fi\nexec \"$@\"\n",
    )
    .unwrap();
    fs::set_permissions(&kache, fs::Permissions::from_mode(0o755)).unwrap();
    bin
}

fn run_oxide(root: &Path, bin: &Path, args: &[&str], extra_env: &[(&str, &str)]) -> Output {
    let mut command = private_env(root, bin, &root.join("pool"));
    command
        .current_dir(root.join("app"))
        .env("OXIDE_POOL_CREATE", "1")
        .env("OXIDE_POOL_CAP", "512MiB")
        .env("OXIDE_TASK_SCRATCH_ROOT", root)
        .args(args);
    for (name, value) in extra_env {
        command.env(name, value);
    }
    command.output().unwrap()
}

#[test]
fn default_vs_verbose_summary_hides_internals_by_default() {
    let scratch = Scratch::new("cli-papercuts");
    let root = scratch.path();
    let bin = setup_fake_project(root);

    let default_out = run_oxide(root, &bin, &["build", "--release"], &[]);
    let default_stderr = String::from_utf8_lossy(&default_out.stderr);
    assert!(default_out.status.success(), "{default_stderr}");
    // One-time pool creation announces `directory-budget-v1`; check the post-build summary lines.
    let summary_lines: Vec<&str> = default_stderr
        .lines()
        .filter(|line| !line.starts_with("oxide: creating "))
        .collect();
    let default_summary = summary_lines.join("\n");
    assert!(
        default_summary.contains("oxide: release · slot "),
        "{default_summary}"
    );
    assert!(
        default_summary.contains("cache: kache"),
        "{default_summary}"
    );
    assert!(
        !default_summary.contains('\x1b'),
        "non-TTY should be plain: {default_summary}"
    );
    assert!(!default_summary.contains("MiB budget"), "{default_summary}");
    assert!(
        !default_summary.contains("directory-budget-v1"),
        "{default_summary}"
    );
    assert!(
        !default_summary.contains("oxide: detail:"),
        "{default_summary}"
    );
    assert!(!default_summary.contains("temp:"), "{default_summary}");
    assert!(!default_summary.contains("outputs:"), "{default_summary}");
    assert!(
        !default_summary.contains("oxide-kache-cache-v1"),
        "{default_summary}"
    );

    let verbose_out = run_oxide(
        root,
        &bin,
        &["build", "--release"],
        &[("OXIDE_VERBOSE", "1")],
    );
    let verbose_stderr = String::from_utf8_lossy(&verbose_out.stderr);
    assert!(verbose_out.status.success(), "{verbose_stderr}");
    assert!(
        verbose_stderr.contains("oxide: release · slot "),
        "{verbose_stderr}"
    );
    assert!(
        verbose_stderr.contains("oxide: detail:"),
        "{verbose_stderr}"
    );
    assert!(verbose_stderr.contains("MiB budget"), "{verbose_stderr}");
    assert!(
        verbose_stderr.contains("directory-budget-v1"),
        "{verbose_stderr}"
    );
    assert!(
        verbose_stderr.contains("oxide: cache: kache ("),
        "{verbose_stderr}"
    );
    assert!(
        verbose_stderr.contains("oxide-kache-cache-v1"),
        "{verbose_stderr}"
    );
    assert!(verbose_stderr.contains("oxide: temp:"), "{verbose_stderr}");
    assert!(
        verbose_stderr.contains("oxide: outputs: target/"),
        "{verbose_stderr}"
    );
}

#[test]
fn color_env_vars_control_ansi_sequences_on_non_tty() {
    let scratch = Scratch::new("cli-papercuts");
    let root = scratch.path();
    let bin = setup_fake_project(root);

    // CLICOLOR_FORCE=1 forces colour even when stderr is a pipe, keeping literal `oxide:` prefixes.
    let clicolor = run_oxide(root, &bin, &["check"], &[("CLICOLOR_FORCE", "1")]);
    let clicolor_stderr = String::from_utf8_lossy(&clicolor.stderr);
    assert!(clicolor.status.success(), "{clicolor_stderr}");
    assert!(
        clicolor_stderr.lines().any(|line| line.starts_with("oxide: \x1b[1;36mquick\x1b[0m")),
        "forced-colour lines must start with literal `oxide:` and colour fields: {clicolor_stderr:?}"
    );

    // CARGO_TERM_COLOR=always forces colour even when stderr is a pipe.
    let cargo_always = run_oxide(root, &bin, &["check"], &[("CARGO_TERM_COLOR", "always")]);
    let cargo_stderr = String::from_utf8_lossy(&cargo_always.stderr);
    assert!(cargo_always.status.success(), "{cargo_stderr}");
    assert!(
        cargo_stderr
            .lines()
            .any(|line| line.starts_with("oxide: \x1b[1;36mquick\x1b[0m")),
        "{cargo_stderr:?}"
    );

    // CLICOLOR_FORCE=1 overrides CARGO_TERM_COLOR=never when NO_COLOR is unset.
    let forced_over_cargo_never = run_oxide(
        root,
        &bin,
        &["check"],
        &[("CLICOLOR_FORCE", "1"), ("CARGO_TERM_COLOR", "never")],
    );
    let forced_stderr = String::from_utf8_lossy(&forced_over_cargo_never.stderr);
    assert!(forced_over_cargo_never.status.success(), "{forced_stderr}");
    assert!(
        forced_stderr
            .lines()
            .any(|line| line.starts_with("oxide: \x1b[1;36mquick\x1b[0m")),
        "CLICOLOR_FORCE=1 should override CARGO_TERM_COLOR=never: {forced_stderr:?}"
    );

    // NO_COLOR overrides forced colour.
    let no_color = run_oxide(
        root,
        &bin,
        &["check"],
        &[
            ("NO_COLOR", "1"),
            ("CLICOLOR_FORCE", "1"),
            ("CARGO_TERM_COLOR", "always"),
        ],
    );
    let no_color_stderr = String::from_utf8_lossy(&no_color.stderr);
    assert!(no_color.status.success(), "{no_color_stderr}");
    assert!(
        !no_color_stderr.contains('\x1b'),
        "NO_COLOR must suppress escapes: {no_color_stderr:?}"
    );

    // Errors keep literal `oxide:` at column 0 and colour `error:` when forced.
    let error_out = run_oxide(
        root,
        &bin,
        &["check", "--target-dir", "bad"],
        &[("CLICOLOR_FORCE", "1")],
    );
    let error_stderr = String::from_utf8_lossy(&error_out.stderr);
    assert!(!error_out.status.success());
    assert!(
        error_stderr
            .lines()
            .any(|line| line.starts_with("oxide: \x1b[1;31merror:\x1b[0m")),
        "{error_stderr:?}"
    );
}
