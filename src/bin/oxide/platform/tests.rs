//! Platform runs against a real Barge account on fixtures and a fake machine
//! transport: nothing here contacts a machine.

use super::command::{self, Caller, RemoteCommand};
use super::remote::{self, Event, Pipe, Transport};
use super::source::{self, Purpose};
use super::*;
use crate::cli::{parse_exec, parse_leased, Profile};
use barge::run::{LogRef, MachineLease, Platform, RunOutcome, RunResult, RunStage};
use sha2::{Digest, Sha256};
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

/// A platform no host running these tests has.
const FOREIGN: &str = "plan9-x86_64";
const LOG: &str = "barge://fake/v1/runs/logs/0123";

fn args(values: &[&str]) -> Vec<OsString> {
    values.iter().map(OsString::from).collect()
}

fn invocation(command: &str, rest: &[&str]) -> Invocation {
    parse_leased(command, &args(rest)).unwrap()
}

fn environment(values: &[(&str, &str)]) -> Vec<(OsString, OsString)> {
    values
        .iter()
        .map(|(name, value)| (name.into(), value.into()))
        .collect()
}

fn digest(bytes: &[u8]) -> String {
    let mut digest = String::from("sha256:");
    for byte in Sha256::digest(bytes) {
        digest.push_str(&format!("{byte:02x}"));
    }
    digest
}

fn host_platform() -> String {
    format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
}

/// A committed checkout and a private Barge account, removed on drop.
struct Fixture {
    root: PathBuf,
    repo: PathBuf,
    barge: Barge,
}

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "oxide-platform-test-{}-{}-{}",
            std::process::id(),
            crate::process::now_ms(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let repo = root.join("repo");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        let root = root.canonicalize().unwrap();
        let repo = root.join("repo");
        let barge = Barge::open_with(
            root.join("barge"),
            barge::os::platform(),
            std::sync::Arc::new(barge::SystemClock::new()),
        )
        .unwrap();
        let fixture = Self { root, repo, barge };
        fixture.git(&["init", "--quiet", "--initial-branch=main"]);
        fixture.write(
            "Cargo.toml",
            "[package]\nname = \"app\"\nversion = \"0.0.0\"\n",
        );
        fixture.write("src/lib.rs", "pub fn one() -> u8 { 1 }\n");
        fixture.write(".gitignore", "ignored.txt\ntarget/\n");
        fixture.commit();
        fixture.git(&[
            "config",
            "remote.origin.url",
            "https://user:secret@Example.test/project.git",
        ]);
        fixture
    }

    fn write(&self, path: &str, contents: impl AsRef<[u8]>) {
        let path = self.repo.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    }

    fn git_in(&self, directory: &Path, args: &[&str]) -> String {
        let mut command = Command::new("git");
        crate::guidance::remove_git_environment(&mut command);
        let output = command
            .current_dir(directory)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args([
                "-c",
                "user.name=fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    fn git(&self, args: &[&str]) -> String {
        self.git_in(&self.repo, args)
    }

    fn commit(&self) {
        self.git(&["add", "-A"]);
        self.git(&["commit", "--quiet", "-m", "fixture"]);
    }

    fn targets(&self, document: serde_json::Value) {
        std::fs::write(
            self.barge.state_dir().join("run-targets.json"),
            document.to_string(),
        )
        .unwrap();
    }

    /// One remote machine with one slot.
    fn machine(&self, platform: &str) {
        self.targets(serde_json::json!({
            "remote": [{"machine": "fake", "platform": platform, "max": 1}]
        }));
    }

    fn leases(&self) -> usize {
        self.barge.machine_status().unwrap().leases.len()
    }

    /// Take the fixture machine's only slot.
    fn occupy(&self) -> MachineLease {
        let mut request = RunRequest {
            platform: PlatformConstraint::Any,
            needs: Capabilities::default(),
            source: RunSource {
                repo: "other".to_owned(),
                base: "0000000".to_owned(),
                tree: "tree".to_owned(),
                bundle: None,
                patch: None,
            },
            command: Vec::new(),
            env: Default::default(),
            budget: Duration::from_secs(1),
            fallback: Fallback::RemoteOnly,
            container_project: None,
            owner: RunOwner::Checkout(self.repo.clone()),
            outputs: Vec::new(),
            outputs_max_bytes: None,
        };
        request.fallback = Fallback::RemoteOnly;
        match self.barge.run_resolve(&request, None, &mut |_| {}).unwrap() {
            Resolution::Remote { lease } => lease,
            other => panic!("no lease: {other:?}"),
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// What the fake machine does with a run.
enum Script {
    Finish(RunOutcome),
    /// A result is confirmed without ever reaching the machine's stream.
    Unconfirmed,
    /// Wait to be cancelled, after saying the command started if asked.
    UntilCancelled {
        started: bool,
    },
    Panic,
}

struct Fake {
    script: Script,
    output: Vec<(Pipe, &'static [u8])>,
    /// The retained log; `None` means exactly the live output.
    log: Option<&'static [u8]>,
    requests: RefCell<Vec<(RunRequest, Option<Vec<u8>>)>>,
    fetched: Cell<u32>,
}

impl Fake {
    fn new(script: Script) -> Self {
        Self {
            script,
            output: Vec::new(),
            log: None,
            requests: RefCell::default(),
            fetched: Cell::new(0),
        }
    }

    fn exits(code: i32) -> Self {
        Self::new(Script::Finish(RunOutcome::Exited { code }))
    }

    fn fails() -> Self {
        Self::new(Script::Finish(RunOutcome::Infrastructure {
            stage: RunStage::Connecting,
            reason: "no route".to_owned(),
        }))
    }

    fn retained(&self) -> Vec<u8> {
        self.log.map_or_else(
            || {
                self.output
                    .iter()
                    .flat_map(|(_, data)| data.to_vec())
                    .collect()
            },
            <[u8]>::to_vec,
        )
    }
}

impl Transport for Fake {
    fn run_remote_with_cancel(
        &self,
        lease: &MachineLease,
        request: &RunRequest,
        events: &mut dyn FnMut(Event<'_>),
        cancelled: &AtomicBool,
    ) -> Result<RunResult, String> {
        // The patch exists for as long as the call does.
        let patch = request
            .source
            .patch
            .as_ref()
            .map(|path| std::fs::read(path).unwrap());
        self.requests.borrow_mut().push((request.clone(), patch));
        let mut outcome = match &self.script {
            Script::Finish(outcome) => outcome.clone(),
            Script::Unconfirmed => {
                events(Event::Stage(RunStage::Running));
                return Err("outcome of remote run 0123 is unconfirmed".to_owned());
            }
            Script::UntilCancelled { started } => {
                if *started {
                    events(Event::Stage(RunStage::Running));
                }
                let limit = Instant::now() + Duration::from_secs(20);
                while !cancelled.load(Ordering::SeqCst) {
                    assert!(Instant::now() < limit, "the run was never cancelled");
                    std::thread::sleep(Duration::from_millis(5));
                }
                RunOutcome::Cancelled
            }
            Script::Panic => panic!("the transport panicked"),
        };
        if cancelled.load(Ordering::SeqCst) {
            outcome = RunOutcome::Cancelled;
        }
        events(Event::Stage(RunStage::Waking));
        for (pipe, data) in &self.output {
            events(Event::Output(*pipe, data));
        }
        Ok(RunResult {
            machine: lease.machine().to_owned(),
            platform: lease.platform().clone(),
            repo: request.source.repo.clone(),
            base: request.source.base.clone(),
            patch_digest: None,
            tree: request.source.tree.clone(),
            toolchain: Some("rustc 1.100.0".to_owned()),
            command: request.command.clone(),
            started_ms: 1,
            finished_ms: 2,
            waking_ms: Some(4_100),
            outcome,
            log: LogRef {
                digest: digest(&self.retained()),
                location: LOG.to_owned(),
            },
            area: None,
            outputs: Vec::new(),
        })
    }

    fn fetch_log(&self, log: &LogRef) -> Result<Vec<u8>, String> {
        assert_eq!(log.location, LOG);
        self.fetched.set(self.fetched.get() + 1);
        Ok(self.retained())
    }
}

/// One dispatch and everything it wrote.
struct Ran {
    result: Result<Dispatch, String>,
    stdout: String,
    stderr: String,
}

impl Ran {
    fn code(&self) -> u8 {
        match &self.result {
            Ok(Dispatch::Exit(code)) => *code,
            other => panic!("expected an exit code, got {other:?}\n{}", self.stderr),
        }
    }
}

struct Setup<'a> {
    transport: Option<&'a Fake>,
    admission: Option<Duration>,
    execution: Option<Duration>,
    interrupted: &'a (dyn Fn() -> Option<i32> + Sync),
    environment: Vec<(OsString, OsString)>,
}

impl<'a> Setup<'a> {
    fn new(transport: &'a Fake) -> Self {
        Self {
            transport: Some(transport),
            admission: None,
            execution: None,
            interrupted: &|| None,
            environment: Vec::new(),
        }
    }

    fn run(self, fixture: &Fixture, invocation: &Invocation) -> Ran {
        let selection = select(invocation, |_| None).unwrap().unwrap();
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        let result = {
            let mut host = Host {
                cwd: fixture.repo.clone(),
                environment: self.environment,
                bypass_wrapper: true,
                admission: self.admission.map(|window| Instant::now() + window),
                execution: self.execution,
                interrupted: self.interrupted,
                transport: self.transport.map(|fake| fake as &dyn Transport),
                stdout: &mut stdout,
                stderr: &mut stderr,
            };
            dispatch(&mut host, invocation, selection, || {
                Ok(fixture.barge.clone())
            })
        };
        Ran {
            result,
            stdout: String::from_utf8_lossy(&stdout).into_owned(),
            stderr: String::from_utf8_lossy(&stderr).into_owned(),
        }
    }
}

fn recorded(path: &Path) -> RunResult {
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

#[test]
fn constraints_take_barges_forms_and_equivalences() {
    let matches = |text: &str, os: &str, arch: &str| {
        constraint::parse(text).unwrap().matches(&Platform {
            os: os.to_owned(),
            arch: arch.to_owned(),
        })
    };
    assert_eq!(constraint::parse("any").unwrap(), PlatformConstraint::Any);
    assert_eq!(
        constraint::parse("linux-any").unwrap(),
        PlatformConstraint::Os("linux".to_owned())
    );
    assert!(matches("linux-x86_64", "linux", "x86_64"));
    assert!(matches("linux-amd64", "linux", "x86_64"));
    assert!(matches("linux-arm64", "linux", "aarch64"));
    assert!(matches("darwin-arm64", "macos", "aarch64"));
    assert!(matches("macos-aarch64", "macos", "aarch64"));
    assert!(matches("darwin-any", "macos", "x86_64"));
    assert!(!matches("linux-x86_64", "linux", "aarch64"));
    assert!(!matches("linux-any", "macos", "aarch64"));
    for text in [
        "",
        "linux",
        "linux-",
        "-x86_64",
        "Linux-x86_64",
        "any-x86_64",
        "any-any",
        "linux x86_64",
        "21",
    ] {
        let error = constraint::parse(text).unwrap_err();
        assert!(error.contains("is not a platform"), "{text}: {error}");
    }
}

#[test]
fn only_verification_commands_take_the_platform_flags() {
    for (command, rest) in [
        ("check", &["--platform", "linux-any"][..]),
        ("clippy", &["--platform=linux-any"]),
        ("test", &["--lib", "--platform", "linux-any"]),
        ("nextest", &["run", "--platform", "linux-any"]),
        ("nextest", &["--platform", "linux-any", "r"]),
    ] {
        let parsed = invocation(command, rest);
        assert_eq!(parsed.platform.as_deref(), Some("linux-any"), "{rest:?}");
        assert!(
            !parsed
                .cargo_args
                .iter()
                .any(|argument| argument.to_string_lossy().contains("linux-any")),
            "{rest:?}: {:?}",
            parsed.cargo_args
        );
    }
    for flag in ["--platform=linux-any", "--run-result=r.json"] {
        for (command, rest) in [
            ("build", &[][..]),
            ("run", &[]),
            ("doc", &[]),
            ("bench", &[]),
            ("fix", &[]),
            ("rustc", &[]),
            ("nextest", &["list"]),
            ("llvm-cov", &[]),
        ] {
            let mut given = args(rest);
            given.push(flag.into());
            let error = parse_leased(command, &given).unwrap_err();
            assert!(error.contains("is needed locally"), "{command}: {error}");
        }
        let error = parse_exec(&args(&[flag, "--", "make"])).unwrap_err();
        assert!(error.contains("is needed locally"), "{error}");
    }
    assert!(crate::cli::refuse_unleased_platform("fmt", &args(&["--platform", "any"])).is_err());
    // A tool's own flag, and anything after `--`, is left alone.
    let tool = invocation("ndk", &["--platform", "21", "build"]);
    assert_eq!(tool.platform, None);
    assert_eq!(tool.cargo_args, args(&["ndk", "--platform", "21", "build"]));
    let after = invocation("test", &["--", "--platform", "linux-any"]);
    assert_eq!(after.platform, None);
    assert_eq!(
        after.cargo_args,
        args(&["test", "--", "--platform", "linux-any"])
    );
    // The budget prefix still works around the flag.
    let budgeted = invocation(
        "check",
        &["--platform", "any", "--admission-budget", "30s", "--locked"],
    );
    assert_eq!(budgeted.budget.admission, Some(Duration::from_secs(30)));
    assert_eq!(budgeted.cargo_args, args(&["check", "--locked"]));
    for bad in [
        &["--platform"][..],
        &["--platform="],
        &["--platform", "--", "x"],
        &["--platform", "any", "--platform", "any"],
        &["--run-result"],
        &["--platform", "--help"],
        &["--run-result", "--locked"],
    ] {
        assert!(parse_leased("check", &args(bad)).is_err(), "{bad:?}");
    }
}

#[test]
fn flags_win_over_variables_and_neither_changes_nothing() {
    let variables = |name: &str| match name {
        PLATFORM_ENV => Some(OsString::from("linux-any")),
        RUN_RESULT_ENV => Some(OsString::from("/records/from-env.json")),
        _ => None,
    };
    let plain = invocation("check", &[]);
    assert!(select(&plain, |_| None).unwrap().is_none());
    assert!(select(&plain, |_| Some(OsString::new())).unwrap().is_none());
    let chosen = select(&plain, variables).unwrap().unwrap();
    assert_eq!(chosen.platform.unwrap().0, "linux-any");
    assert_eq!(
        chosen.run_result.unwrap(),
        PathBuf::from("/records/from-env.json")
    );
    let flagged = invocation(
        "check",
        &[
            "--platform",
            "darwin-arm64",
            "--run-result",
            "/records/flag.json",
        ],
    );
    let chosen = select(&flagged, variables).unwrap().unwrap();
    assert_eq!(chosen.platform.unwrap().0, "darwin-arm64");
    assert_eq!(
        chosen.run_result.unwrap(),
        PathBuf::from("/records/flag.json")
    );
    // Commands whose output is needed here ignore the variables.
    for ineligible in [invocation("build", &[]), invocation("nextest", &["list"])] {
        assert!(select(&ineligible, variables).unwrap().is_none());
    }
    let error = select(&plain, |name| {
        (name == PLATFORM_ENV).then(|| OsString::from("linux"))
    })
    .unwrap_err();
    assert!(error.starts_with("OXIDE_PLATFORM: "), "{error}");
}

fn build_in(
    fixture: &Fixture,
    cwd: &str,
    invocation: &Invocation,
    variables: &[(&str, &str)],
) -> Result<RemoteCommand, String> {
    let variables = environment(variables);
    command::build(
        invocation,
        &Caller {
            root: &fixture.repo,
            cwd: &fixture.repo.join(cwd).canonicalize().unwrap(),
            environment: &variables,
            bypass_wrapper: true,
        },
    )
}

#[test]
fn the_remote_command_carries_the_recipe_as_config() {
    let fixture = Fixture::new();
    let argv = |command: &str, rest: &[&str]| {
        build_in(&fixture, "", &invocation(command, rest), &[])
            .unwrap()
            .argv
    };
    let quick = r#"profile.dev.debug="line-tables-only""#;
    assert_eq!(
        argv("check", &["--workspace", "--locked"]),
        [
            "cargo",
            "check",
            "--workspace",
            "--locked",
            "--config",
            quick
        ]
    );
    assert_eq!(
        argv("test", &["--no-dep-debug", "--", "--test-threads=1"]),
        [
            "cargo",
            "test",
            "--config",
            quick,
            "--config",
            crate::cli::NO_DEP_DEBUG_CONFIG,
            "--",
            "--test-threads=1"
        ]
    );
    assert_eq!(
        argv("check", &["--release"]),
        ["cargo", "check", "--release"]
    );
    assert_eq!(
        argv("clippy", &["--profile", "debug"]),
        [
            "cargo",
            "clippy",
            "--config",
            r#"profile.dev.debug="full""#,
            "--config",
            r#"profile.dev.build-override.debug="full""#
        ]
    );
    assert_eq!(
        argv("nextest", &["run", "-E", "all()"]),
        ["cargo", "nextest", "run", "-E", "all()", "--config", quick]
    );
    let legacy = argv("check", &["--cargo-profile", "oxide-quick"]);
    for value in crate::cli::LEGACY_PROFILE_CONFIG {
        assert!(
            legacy.iter().any(|argument| argument == value),
            "{legacy:?}"
        );
    }
}

/// Each `--config` recipe states what the local environment recipe states.
#[test]
fn config_recipes_match_the_environment_recipes() {
    let as_config = |name: &str, value: &str| {
        let rest = name.strip_prefix("CARGO_PROFILE_").unwrap();
        let (profile, key) = ["OXIDE_QUICK", "OXIDE_DEBUG", "DEV"]
            .iter()
            .find_map(|profile| {
                rest.strip_prefix(profile)
                    .and_then(|key| key.strip_prefix('_'))
                    .map(|key| (*profile, key))
            })
            .unwrap();
        let key = key.replace("BUILD_OVERRIDE_", "BUILD_OVERRIDE.");
        format!(
            "profile.{}.{}=\"{value}\"",
            profile.to_lowercase().replace('_', "-"),
            key.to_lowercase().replace('_', "-")
        )
    };
    for profile in [Profile::Quick, Profile::Debug, Profile::Release] {
        let expected: Vec<String> = profile
            .dev_recipe()
            .iter()
            .filter_map(|(name, value)| value.map(|value| as_config(name, value)))
            .collect();
        assert_eq!(profile.config_recipe(), expected);
    }
    let legacy: Vec<String> = crate::cli::LEGACY_PROFILE_ENVIRONMENT
        .iter()
        .map(|(name, value)| as_config(name, value))
        .collect();
    assert_eq!(crate::cli::LEGACY_PROFILE_CONFIG.to_vec(), legacy);
}

#[test]
fn only_allowlisted_variables_travel() {
    let fixture = Fixture::new();
    let variables = [
        ("RUSTFLAGS", "-D warnings"),
        ("CARGO_INCREMENTAL", "0"),
        ("CARGO_PROFILE_RELEASE_LTO", "true"),
        ("CARGO_PROFILE_DEV_DEBUG", "full"),
        ("CARGO_PROFILE_DEV_BUILD_OVERRIDE_DEBUG", "full"),
        ("HOME", "/home/someone"),
        ("PATH", "/usr/bin"),
        ("TMPDIR", "/var/folders/xy"),
        ("CARGO_HOME", "/home/someone/.cargo"),
        ("CARGO_TARGET_DIR", "/elsewhere"),
        ("CARGO_BUILD_BUILD_DIR", "/elsewhere"),
        ("RUSTC_WRAPPER", "/usr/local/bin/sccache"),
        ("GITHUB_TOKEN", "secret"),
        ("OXIDE_PLATFORM", "linux-any"),
    ];
    let sent = |values: &[(&str, &str)]| {
        values
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect::<BTreeMap<_, _>>()
    };
    let quick = build_in(&fixture, "", &invocation("check", &[]), &variables).unwrap();
    assert_eq!(
        quick.env,
        sent(&[
            ("CARGO_INCREMENTAL", "0"),
            ("CARGO_PROFILE_RELEASE_LTO", "true"),
            ("RUSTC_WRAPPER", ""),
            ("RUSTFLAGS", "-D warnings"),
        ])
    );
    // Release leaves the caller's dev settings alone, as it does locally.
    let release = build_in(
        &fixture,
        "",
        &invocation("check", &["--release"]),
        &variables,
    )
    .unwrap();
    assert_eq!(release.env["CARGO_PROFILE_DEV_DEBUG"], "full");
}

#[test]
fn the_remote_command_holds_no_local_path() {
    let fixture = Fixture::new();
    fixture.write(
        "member/Cargo.toml",
        "[package]\nname = \"member\"\nversion = \"0.0.0\"\n",
    );
    fixture.write("member/src/lib.rs", "");
    let absolute = fixture.repo.join("member/Cargo.toml");
    let manifest = |cwd: &str, rest: &[&str]| {
        let command = build_in(&fixture, cwd, &invocation("check", rest), &[]).unwrap();
        let at = command
            .argv
            .iter()
            .position(|argument| argument == "--manifest-path")?;
        Some(command.argv[at + 1].clone())
    };
    let relative = Some("member/Cargo.toml".to_owned());
    assert_eq!(
        manifest("", &["--manifest-path", absolute.to_str().unwrap()]),
        relative
    );
    let inline = format!("--manifest-path={}", absolute.display());
    assert_eq!(manifest("", &[&inline]), relative);
    assert_eq!(
        manifest("member/src", &["--manifest-path", "../Cargo.toml"]),
        relative
    );
    // A subdirectory selects its package, as Cargo does there.
    assert_eq!(manifest("member/src", &[]), relative);
    assert_eq!(manifest("src", &[]), None);
    assert_eq!(manifest("", &[]), None);

    std::fs::write(fixture.root.join("Cargo.toml"), "").unwrap();
    let outside = fixture.root.join("Cargo.toml");
    let refused = |rest: &[&str], variables: &[(&str, &str)]| {
        build_in(&fixture, "", &invocation("test", rest), variables).unwrap_err()
    };
    let error = refused(&["--manifest-path", outside.to_str().unwrap()], &[]);
    assert!(error.contains("inside the checkout"), "{error}");
    let in_repo = fixture.repo.join("data").display().to_string();
    for (rest, variables) in [
        (vec!["--", in_repo.as_str()], vec![]),
        (vec!["--config", "env.X='/Users/someone/x'"], vec![]),
        (vec![], vec![("RUSTFLAGS", "-L/Volumes/disk/lib")]),
        (
            vec!["--", "/home/someone/data"],
            vec![("HOME", "/home/someone")],
        ),
        (vec![], vec![("RUSTUP_TOOLCHAIN", "/private/toolchain")]),
    ] {
        let error = refused(&rest, &variables);
        assert!(
            error.contains("local path"),
            "{rest:?} {variables:?}: {error}"
        );
    }

    fixture.write("member/.cargo/config.toml", "");
    let error = build_in(&fixture, "member", &invocation("check", &[]), &[]).unwrap_err();
    assert!(error.contains("member/.cargo/config.toml"), "{error}");
    let error = build_in(&fixture, "", &invocation("clippy", &["--fix"]), &[]).unwrap_err();
    assert!(error.contains("--fix"), "{error}");
    let error = command::build(
        &invocation("check", &[]),
        &Caller {
            root: &fixture.repo,
            cwd: &fixture.root,
            environment: &[],
            bypass_wrapper: false,
        },
    )
    .unwrap_err();
    assert!(error.contains("inside the checkout"), "{error}");
}

/// Apply the snapshot's patch to a fresh checkout of its base, as the machine
/// does, and check that it produces the expected tree.
fn reproduces(fixture: &Fixture, snapshot: &source::Snapshot) {
    let copy = fixture.root.join("machine");
    let _ = std::fs::remove_dir_all(&copy);
    fixture.git_in(
        &fixture.root,
        &["clone", "--quiet", "--no-checkout", "repo", "machine"],
    );
    fixture.git_in(&copy, &["checkout", "--quiet", "--detach", &snapshot.base]);
    if let Some(patch) = &snapshot.patch {
        fixture.git_in(&copy, &["apply", "--index", patch.path.to_str().unwrap()]);
    }
    assert_eq!(fixture.git_in(&copy, &["write-tree"]), snapshot.tree);
}

#[test]
fn a_clean_checkout_has_no_patch() {
    let fixture = Fixture::new();
    let snapshot = source::snapshot(&fixture.repo, Purpose::Platform).unwrap();
    assert_eq!(snapshot.base, fixture.git(&["rev-parse", "HEAD"]));
    assert_eq!(snapshot.tree, fixture.git(&["rev-parse", "HEAD^{tree}"]));
    assert!(snapshot.patch.is_none());
    assert_eq!(snapshot.repo, "https://example.test/project");
    reproduces(&fixture, &snapshot);
    // A repository with no server origin is named without a local path.
    fixture.git(&["config", "remote.origin.url", "/srv/mirror.git"]);
    let local = source::snapshot(&fixture.repo, Purpose::Platform).unwrap();
    assert!(local.repo.starts_with("git:"), "{}", local.repo);
    assert!(!local.repo.contains('/'), "{}", local.repo);
}

#[test]
fn working_changes_travel_without_touching_the_index() {
    let fixture = Fixture::new();
    fixture.write("removed.txt", "gone soon\n");
    fixture.write("hidden.txt", "committed\n");
    fixture.commit();
    fixture.git(&["update-index", "--assume-unchanged", "hidden.txt"]);
    fixture.write("hidden.txt", "edited behind the index\n");
    fixture.write("src/lib.rs", "pub fn one() -> u8 { 2 }\n");
    fixture.write("new.bin", [0_u8, 159, 146, 150, 0, 1]);
    fixture.write("ignored.txt", "never sent\n");
    fixture.write("staged.txt", "staged\n");
    fixture.git(&["add", "staged.txt"]);
    fixture.write("staged.txt", "staged then edited\n");
    std::fs::remove_file(fixture.repo.join("removed.txt")).unwrap();
    let index = std::fs::read(fixture.repo.join(".git/index")).unwrap();
    let status = fixture.git(&["--no-optional-locks", "status", "--porcelain"]);

    let snapshot = source::snapshot(&fixture.repo, Purpose::Platform).unwrap();

    assert_eq!(
        std::fs::read(fixture.repo.join(".git/index")).unwrap(),
        index
    );
    assert_eq!(
        fixture.git(&["--no-optional-locks", "status", "--porcelain"]),
        status
    );
    let listing = fixture.git(&["ls-tree", "-r", "--name-only", &snapshot.tree]);
    assert_eq!(
        listing.lines().collect::<Vec<_>>(),
        [
            ".gitignore",
            "Cargo.toml",
            "hidden.txt",
            "new.bin",
            "src/lib.rs",
            "staged.txt"
        ]
    );
    for (path, expected) in [
        ("hidden.txt", "edited behind the index"),
        ("staged.txt", "staged then edited"),
    ] {
        assert_eq!(
            fixture.git(&["cat-file", "blob", &format!("{}:{path}", snapshot.tree)]),
            expected
        );
    }
    let patch = snapshot.patch.as_ref().unwrap();
    assert_eq!(patch.digest, digest(&std::fs::read(&patch.path).unwrap()));
    reproduces(&fixture, &snapshot);
    let path = patch.path.clone();
    drop(snapshot);
    assert!(!path.exists(), "the patch outlived its snapshot");
}

#[test]
fn submodules_and_lfs_are_refused_before_barge() {
    let refusal = |prepare: &dyn Fn(&Fixture)| {
        let fixture = Fixture::new();
        prepare(&fixture);
        // Evidence for a local run accepts what a machine cannot run.
        source::snapshot(&fixture.repo, Purpose::Record).unwrap();
        let fake = Fake::exits(0);
        fixture.machine(FOREIGN);
        let ran = Setup::new(&fake).run(&fixture, &invocation("check", &["--platform", FOREIGN]));
        assert_eq!(fixture.leases(), 0);
        assert!(fake.requests.borrow().is_empty());
        ran.result.unwrap_err()
    };
    let gitlink = refusal(&|fixture| {
        let head = fixture.git(&["rev-parse", "HEAD"]);
        std::fs::create_dir(fixture.repo.join("vendor")).unwrap();
        fixture.git(&[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{head},vendor"),
        ]);
    });
    assert!(gitlink.contains("submodules (vendor)"), "{gitlink}");
    let modules = refusal(&|fixture| fixture.write(".gitmodules", ""));
    assert!(modules.contains("submodules"), "{modules}");
    let attribute = refusal(&|fixture| {
        fixture.write(".gitattributes", "*.big filter=lfs\n");
        fixture.write("asset.big", "bytes");
    });
    assert!(attribute.contains("Git LFS (asset.big)"), "{attribute}");
    let pointer = refusal(&|fixture| {
        fixture.write(
            "pointer.dat",
            "version https://git-lfs.github.com/spec/v1\noid sha256:00\nsize 1\n",
        )
    });
    assert!(pointer.contains("Git LFS (pointer.dat)"), "{pointer}");
    // Mentioning the pointer line is not a pointer.
    let fixture = Fixture::new();
    fixture.write(
        "notes.md",
        "A pointer starts `version https://git-lfs.github.com/spec/v1`.\n",
    );
    source::snapshot(&fixture.repo, Purpose::Platform).unwrap();
}

#[test]
fn outcomes_map_to_exit_codes() {
    for (outcome, code) in [
        (RunOutcome::Exited { code: 0 }, 0),
        (RunOutcome::Exited { code: 101 }, 101),
        (RunOutcome::Exited { code: 256 }, 1),
        (RunOutcome::Exited { code: -1 }, 1),
        (RunOutcome::Signalled { signal: 9 }, 137),
        (RunOutcome::Cancelled, 130),
        (RunOutcome::BudgetExpired, 125),
    ] {
        assert_eq!(remote::exit_code(&outcome), code, "{outcome:?}");
    }
}

#[test]
fn a_remote_run_streams_records_summarises_and_returns_the_lease() {
    for (outcome, code, shown) in [
        (RunOutcome::Exited { code: 0 }, 0, "exited 0"),
        (RunOutcome::Exited { code: 101 }, 101, "exited 101"),
        (RunOutcome::Signalled { signal: 11 }, 139, "signalled 11"),
        (RunOutcome::Cancelled, 130, "cancelled"),
        (RunOutcome::BudgetExpired, 125, "budget expired"),
    ] {
        let fixture = Fixture::new();
        fixture.machine(FOREIGN);
        fixture.write("src/lib.rs", "pub fn one() -> u8 { 3 }\n");
        let record = fixture.root.join("result.json");
        let mut fake = Fake::new(Script::Finish(outcome.clone()));
        fake.output = vec![
            (Pipe::Stdout, b"to stdout\n"),
            (Pipe::Stderr, b"to stderr\n"),
        ];
        let mut setup = Setup::new(&fake);
        setup.execution = Some(Duration::from_secs(90));
        setup.environment = environment(&[("RUSTFLAGS", "-D warnings"), ("SECRET", "x")]);

        let ran = setup.run(
            &fixture,
            &invocation(
                "test",
                &[
                    "--platform",
                    FOREIGN,
                    "--run-result",
                    record.to_str().unwrap(),
                ],
            ),
        );

        assert_eq!(ran.code(), code, "{}", ran.stderr);
        assert_eq!(fixture.leases(), 0);
        assert_eq!(ran.stdout, "to stdout\n");
        assert!(ran.stderr.contains("to stderr\n"), "{}", ran.stderr);
        assert!(
            ran.stderr.contains("oxide: waking fake\n"),
            "{}",
            ran.stderr
        );
        let requests = fake.requests.borrow();
        let (request, patch) = &requests[0];
        assert_eq!(request.command[..2], ["cargo", "test"]);
        assert_eq!(request.env["RUSTFLAGS"], "-D warnings");
        assert!(!request.env.contains_key("SECRET"));
        assert_eq!(request.budget, Duration::from_secs(90));
        assert_eq!(request.fallback, Fallback::LocalAllowed);
        assert_eq!(request.owner, RunOwner::Checkout(fixture.repo.clone()));
        assert_eq!(request.source.bundle, None);
        assert!(patch.as_ref().is_some_and(|patch| !patch.is_empty()));
        let tree = &request.source.tree;
        let line = ran
            .stderr
            .lines()
            .find(|line| line.starts_with("oxide: remote "))
            .unwrap();
        assert!(
            line.starts_with(&format!(
                "oxide: remote {FOREIGN} on fake slot 0, tree {}, {shown}, ",
                &tree[..12]
            )),
            "{line}"
        );
        assert!(
            line.ends_with(&format!(
                "s, wake 4.1s, log {LOG}, quick profile, build+execute strategy"
            )),
            "{line}"
        );
        let written = recorded(&record);
        assert_eq!(written.machine, "fake");
        assert_eq!(written.outcome, outcome);
        assert_eq!(&written.tree, tree);
        assert_eq!(written.command, request.command);
        assert_eq!(fake.fetched.get(), 0, "a complete stream needs no log");
    }
}

#[test]
fn nextest_run_keeps_its_strategy_label() {
    let fixture = Fixture::new();
    fixture.machine(FOREIGN);
    let fake = Fake::exits(0);
    let ran = Setup::new(&fake).run(
        &fixture,
        &invocation("nextest", &["run", "--platform", FOREIGN]),
    );
    assert_eq!(ran.code(), 0);
    assert!(
        ran.stderr.contains("build+execute strategy"),
        "{}",
        ran.stderr
    );
    let requests = fake.requests.borrow();
    assert_eq!(
        requests[0].0.budget,
        Duration::from_millis(budget::MAX_DURATION_MS)
    );
    assert_eq!(requests[0].1, None, "a clean checkout sends no patch");
}

#[test]
fn a_longer_remote_log_replaces_missing_live_output() {
    let run = |live: &'static [u8], log: &'static [u8]| {
        let fixture = Fixture::new();
        fixture.machine(FOREIGN);
        let mut fake = Fake::exits(0);
        fake.output = vec![(Pipe::Stdout, live)];
        fake.log = Some(log);
        let ran = Setup::new(&fake).run(&fixture, &invocation("check", &["--platform", FOREIGN]));
        assert_eq!(ran.code(), 0);
        assert_eq!(fake.fetched.get(), 1);
        ran.stderr
    };
    let incomplete = run(b"first\n", b"first\nsecond\n");
    assert!(incomplete.contains("was incomplete"), "{incomplete}");
    assert!(incomplete.contains("first\nsecond\n"), "{incomplete}");
    // The same bytes in another order are not missing output.
    let reordered = run(b"b\na\n", b"a\nb\n");
    assert!(!reordered.contains("was incomplete"), "{reordered}");
}

#[test]
fn infrastructure_falls_back_only_on_a_matching_host() {
    // The host does not match: report the stage and reason, exit 75.
    let fixture = Fixture::new();
    fixture.machine(FOREIGN);
    let record = fixture.root.join("result.json");
    let fake = Fake::fails();
    let ran = Setup::new(&fake).run(
        &fixture,
        &invocation(
            "check",
            &[
                "--platform",
                FOREIGN,
                "--run-result",
                record.to_str().unwrap(),
            ],
        ),
    );
    assert_eq!(ran.code(), 75);
    assert!(
        ran.stderr.contains("failed at Connecting: no route\n"),
        "{}",
        ran.stderr
    );
    assert!(matches!(
        recorded(&record).outcome,
        RunOutcome::Infrastructure { .. }
    ));
    assert_eq!(fixture.leases(), 0);

    // The host matches: run here, recording the local run.
    let platform = host_platform();
    fixture.machine(&platform);
    let fake = Fake::fails();
    let ran = Setup::new(&fake).run(
        &fixture,
        &invocation(
            "check",
            &[
                "--platform",
                &platform,
                "--run-result",
                record.to_str().unwrap(),
            ],
        ),
    );
    assert!(
        ran.stderr.contains("running locally instead"),
        "{}",
        ran.stderr
    );
    assert_eq!(
        fixture.leases(),
        0,
        "the lease goes back before the local run"
    );
    let Ok(Dispatch::Local(Some(local))) = ran.result else {
        panic!("expected a recorded local run");
    };
    assert!(!record.exists(), "the remote failure is not the record");
    local
        .finish(RunOutcome::Exited { code: 0 }, Some(Instant::now()))
        .unwrap();
    assert_eq!(recorded(&record).machine, "local");

    // A command that failed is never run again.
    let fake = Fake::exits(101);
    let ran = Setup::new(&fake).run(&fixture, &invocation("test", &["--platform", &platform]));
    assert_eq!(ran.code(), 101);
    assert_eq!(fake.requests.borrow().len(), 1);

    // Nor is one the caller interrupted.
    let calls = AtomicUsize::new(0);
    let interrupted = || (calls.fetch_add(1, Ordering::SeqCst) >= 3).then_some(libc::SIGINT);
    let fake = Fake::new(Script::Finish(RunOutcome::Infrastructure {
        stage: RunStage::Syncing,
        reason: "lost".to_owned(),
    }));
    let mut setup = Setup::new(&fake);
    setup.interrupted = &interrupted;
    let ran = setup.run(&fixture, &invocation("check", &["--platform", &platform]));
    assert_eq!(ran.code(), 130, "{}", ran.stderr);
    assert_eq!(fixture.leases(), 0);
}

#[test]
fn an_unconfirmed_result_is_reported_and_never_repeated() {
    let fixture = Fixture::new();
    let platform = host_platform();
    fixture.machine(&platform);
    let record = fixture.root.join("result.json");
    // A stale record must not survive to describe this run.
    let first = Fake::exits(0);
    Setup::new(&first).run(
        &fixture,
        &invocation(
            "check",
            &[
                "--platform",
                &platform,
                "--run-result",
                record.to_str().unwrap(),
            ],
        ),
    );
    assert!(record.exists());
    let fake = Fake::new(Script::Unconfirmed);
    let ran = Setup::new(&fake).run(
        &fixture,
        &invocation(
            "test",
            &[
                "--platform",
                &platform,
                "--run-result",
                record.to_str().unwrap(),
            ],
        ),
    );
    assert_eq!(ran.code(), 76);
    assert!(ran.stderr.contains("is unconfirmed"), "{}", ran.stderr);
    assert!(ran.stderr.contains("barge run status"), "{}", ran.stderr);
    assert_eq!(fake.requests.borrow().len(), 1);
    assert!(!record.exists());
    assert_eq!(fixture.leases(), 0);
}

#[test]
fn signals_and_the_admission_window_cancel_a_machine() {
    let fixture = Fixture::new();
    fixture.machine(FOREIGN);
    let check = invocation("check", &["--platform", FOREIGN]);

    let started = AtomicUsize::new(0);
    let interrupted = || (started.fetch_add(1, Ordering::SeqCst) >= 6).then_some(libc::SIGINT);
    let fake = Fake::new(Script::UntilCancelled { started: true });
    let mut setup = Setup::new(&fake);
    setup.interrupted = &interrupted;
    let ran = setup.run(&fixture, &check);
    assert_eq!(ran.code(), 130, "{}", ran.stderr);
    assert_eq!(fixture.leases(), 0);

    // Still preparing when the window closes: the admission deadline.
    let fake = Fake::new(Script::UntilCancelled { started: false });
    let mut setup = Setup::new(&fake);
    setup.admission = Some(Duration::from_secs(5));
    let ran = setup.run(&fixture, &check);
    assert_eq!(ran.code(), 124, "{}", ran.stderr);
    assert_eq!(fake.requests.borrow().len(), 1);
    assert_eq!(fixture.leases(), 0);
}

#[test]
fn a_panic_still_returns_the_lease() {
    let fixture = Fixture::new();
    fixture.machine(FOREIGN);
    let fake = Fake::new(Script::Panic);
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        Setup::new(&fake).run(&fixture, &invocation("check", &["--platform", FOREIGN]));
    }));
    assert!(panicked.is_err());
    assert_eq!(fake.requests.borrow().len(), 1);
    assert_eq!(fixture.leases(), 0);
}

#[test]
fn a_full_machine_is_waited_for_within_admission() {
    let fixture = Fixture::new();
    fixture.machine(FOREIGN);
    let check = invocation("check", &["--platform", FOREIGN]);
    let held = fixture.occupy();
    let waiting = "oxide: waiting for remote capacity on fake (position 1); Ctrl-C cancels\n";

    // The window closes first.
    let fake = Fake::exits(0);
    let mut setup = Setup::new(&fake);
    setup.admission = Some(Duration::from_secs(5));
    let ran = setup.run(&fixture, &check);
    assert_eq!(ran.code(), 124, "{}", ran.stderr);
    assert_eq!(ran.stderr.matches(waiting).count(), 1, "{}", ran.stderr);
    assert!(fake.requests.borrow().is_empty());

    // A signal ends the wait.
    let polls = AtomicUsize::new(0);
    let interrupted = || (polls.fetch_add(1, Ordering::SeqCst) >= 2).then_some(libc::SIGTERM);
    let mut setup = Setup::new(&fake);
    setup.interrupted = &interrupted;
    let ran = setup.run(&fixture, &check);
    assert_eq!(ran.code(), 128 + libc::SIGTERM as u8, "{}", ran.stderr);
    assert_eq!(fixture.leases(), 1, "only the other run's lease remains");

    // The slot frees and the run takes it.
    let barge = fixture.barge.clone();
    let id = held.id().to_owned();
    let release = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(700));
        barge.machine_return(&id).unwrap();
    });
    let ran = Setup::new(&fake).run(&fixture, &check);
    release.join().unwrap();
    assert_eq!(ran.code(), 0, "{}", ran.stderr);
    assert!(ran.stderr.contains(waiting), "{}", ran.stderr);
    assert!(
        ran.stderr.contains("(remote capacity); remote slot ready"),
        "{}",
        ran.stderr
    );
    assert!(ran.stderr.contains(", waited "), "{}", ran.stderr);
    assert_eq!(fixture.leases(), 0);
}

#[test]
fn a_build_without_remote_runs_refuses_a_machine() {
    let fixture = Fixture::new();
    fixture.machine(FOREIGN);
    let fake = Fake::exits(0);
    let mut setup = Setup::new(&fake);
    setup.transport = None;
    let ran = setup.run(&fixture, &invocation("check", &["--platform", FOREIGN]));
    let error = ran.result.unwrap_err();
    assert!(error.contains("`remote-runs` feature"), "{error}");
    assert_eq!(fixture.leases(), 0);
    assert_eq!(remote::transport().is_some(), cfg!(feature = "remote-runs"));
}

#[test]
fn a_command_that_cannot_travel_returns_the_lease() {
    let fixture = Fixture::new();
    fixture.machine(FOREIGN);
    let fake = Fake::exits(0);
    let local = fixture.repo.join("data").display().to_string();
    let ran = Setup::new(&fake).run(
        &fixture,
        &invocation("test", &["--platform", FOREIGN, "--", &local]),
    );
    let error = ran.result.unwrap_err();
    assert!(error.contains("local path"), "{error}");
    assert!(fake.requests.borrow().is_empty());
    assert_eq!(fixture.leases(), 0);
}

#[test]
fn containers_and_denials_are_refused_and_matching_hosts_run_locally() {
    let fixture = Fixture::new();
    let fake = Fake::exits(0);
    let run = |platform: &str| {
        Setup::new(&fake).run(&fixture, &invocation("check", &["--platform", platform]))
    };
    // No targets at all: the host runs its own platform, nothing else.
    for platform in ["any", &host_platform()] {
        let ran = run(platform);
        assert!(
            matches!(ran.result, Ok(Dispatch::Local(None))),
            "{platform}: {:?}",
            ran.result
        );
        assert!(ran.stderr.is_empty(), "{}", ran.stderr);
    }
    let denied = run(FOREIGN).result.unwrap_err();
    assert!(denied.contains("no matching platform"), "{denied}");
    assert!(denied.contains("run-targets.json"), "{denied}");

    fixture.targets(serde_json::json!({
        "local_container": [{"profile": "linux-box", "platforms": [FOREIGN]}]
    }));
    std::fs::write(
        fixture.barge.state_dir().join("container-profiles.json"),
        serde_json::json!({"profiles": [{"name": "linux-box", "max": 1}]}).to_string(),
    )
    .unwrap();
    let container = run(FOREIGN).result.unwrap_err();
    assert!(
        container.contains("local container profile linux-box"),
        "{container}"
    );
    assert!(fixture.barge.container_status().unwrap().is_empty());
    assert!(fake.requests.borrow().is_empty());
}

#[test]
fn a_record_replaces_only_an_earlier_record() {
    let fixture = Fixture::new();
    let other = fixture.repo.join("Cargo.toml");
    let before = std::fs::read(&other).unwrap();
    let error = record::clear(&other).unwrap_err();
    assert!(error.contains("not a run result"), "{error}");
    assert_eq!(std::fs::read(&other).unwrap(), before);
    assert!(record::clear(&fixture.root.join("missing/result.json")).is_err());

    // A local run's record names the source it verified.
    fixture.write("src/lib.rs", "pub fn one() -> u8 { 4 }\n");
    let path = fixture.root.join("local.json");
    let invocation = invocation("test", &["--run-result", path.to_str().unwrap()]);
    let fake = Fake::exits(0);
    let ran = Setup::new(&fake).run(&fixture, &invocation);
    let Ok(Dispatch::Local(Some(local))) = ran.result else {
        panic!("expected a recorded local run: {:?}", ran.result);
    };
    local
        .finish(RunOutcome::Exited { code: 101 }, Some(Instant::now()))
        .unwrap();
    let written = recorded(&path);
    let snapshot = source::snapshot(&fixture.repo, Purpose::Record).unwrap();
    assert_eq!(written.machine, "local");
    assert_eq!(written.platform, constraint::host());
    assert_eq!(written.tree, snapshot.tree);
    assert_eq!(written.base, snapshot.base);
    assert_eq!(written.patch_digest, Some(snapshot.patch.unwrap().digest));
    assert_eq!(written.command, ["cargo", "test"]);
    assert_eq!(written.outcome, RunOutcome::Exited { code: 101 });
    assert!(written.finished_ms >= written.started_ms);
    record::clear(&path).unwrap();
    assert!(!path.exists());
}
