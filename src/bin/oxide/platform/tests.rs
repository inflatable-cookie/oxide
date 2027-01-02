//! Platform runs against a real Barge account on fixtures and a fake machine
//! transport: nothing here contacts a machine.

use super::command::{self, Caller, RemoteCommand};
use super::remote::{self, Event, Pipe, Transport};
use super::source::{self, Purpose};
use super::*;
use crate::cli::{parse_exec, parse_leased, Profile};
use crate::identity::SlotKey;
use crate::store::tests::{init_lease_fixture, permit_snapshot};
use crate::store::{Acquired, Admission, Lease, WaitAccounting};
use barge::run::{
    DisplayLock, LockState, LogRef, MachineLease, NoRemoteStateProbe, Platform, RemoteLiveState,
    RemoteLoad, RemoteStateProbe, RunOutcome, RunResult, RunSourceMode, RunStage, RunVersion,
    SubmoduleMode, UserActivitySource,
};
use sha2::{Digest, Sha256};
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Mutex;

/// A platform no host running these tests has.
#[cfg(target_os = "linux")]
const FOREIGN: &str = "darwin-x86_64";
#[cfg(not(target_os = "linux"))]
const FOREIGN: &str = "linux-x86_64";
const LOG: &str = "barge://fake/v1/runs/logs/0123";

fn args(values: &[&str]) -> Vec<OsString> {
    values.iter().map(OsString::from).collect()
}

/// What the remote prepare launcher sends for the Cargo argv `argv`.
fn sent(argv: &[&str]) -> Vec<String> {
    let argv: Vec<String> = argv.iter().map(|word| (*word).to_owned()).collect();
    command::launch_prepare(&argv)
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
    format!(
        "sha256:{}",
        oxide_storage::lower_hex(&Sha256::digest(bytes))
    )
}

fn host_platform() -> String {
    constraint::shown(&constraint::host())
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
        let root = crate::test_fixture::temp_dir().join(format!(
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
            std::sync::Arc::new(barge::FakeOs::new()),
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

    fn git_in(directory: &Path, args: &[&str]) -> String {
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
        Self::git_in(&self.repo, args)
    }

    fn commit(&self) {
        self.git(&["add", "-A"]);
        self.git(&["commit", "--quiet", "-m", "fixture"]);
    }

    fn targets(&self, document: &serde_json::Value) {
        std::fs::write(
            self.barge.state_dir().join("run-targets.json"),
            document.to_string(),
        )
        .unwrap();
    }

    /// One remote machine with one slot.
    fn machine(&self, platform: &str) {
        self.targets(&serde_json::json!({
            "remote": [{"machine": "fake", "platform": platform, "max": 1}]
        }));
    }

    fn leases(&self) -> usize {
        self.barge.machine_status().unwrap().leases.len()
    }

    /// Take the fixture machine's only slot.
    fn occupy(&self) -> MachineLease {
        let request = RunRequest {
            platform: PlatformConstraint::Any,
            needs: Capabilities::default(),
            image: None,
            source: RunSource {
                repo: "other".to_owned(),
                base: "0000000".to_owned(),
                tree: "tree".to_owned(),
                bundle: None,
                archive: None,
                patch: None,
            },
            command: Vec::new(),
            cwd: None,
            env: BTreeMap::new(),
            env_place_defaults: BTreeMap::new(),
            budget: Duration::from_secs(1),
            fallback: Fallback::RemoteOnly,
            container_project: None,
            owner: RunOwner::Checkout(self.repo.clone()),
            outputs: Vec::new(),
            outputs_max_bytes: None,
            secrets: Vec::new(),
            version: RunVersion::V2,
            prepare: None,
            command_offline: false,
            submodules: None,
        };
        match self.barge.run_resolve(&request, None, &mut |_| {}).unwrap() {
            Resolution::Remote { lease, .. } => lease,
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
    source_mode: Option<RunSourceMode>,
    output: Vec<(Pipe, &'static [u8])>,
    /// The retained log; `None` means exactly the live output.
    log: Option<&'static [u8]>,
    requests: RefCell<Vec<(RunRequest, Option<Vec<u8>>)>>,
    fetched: Cell<u32>,
    /// Tests drive a window past the machine's own progress: `called` once the
    /// machine holds the request, and `reported_start` once it has said the
    /// command is running. Both are read from the watch thread, so they are
    /// atomics rather than cells.
    called: AtomicBool,
    reported_start: AtomicBool,
    /// What the machine's compiler probe reports.
    toolchain: Option<&'static str>,
    image: Option<&'static str>,
    /// Barge's stage that ended the run before its command, when one did.
    failed_stage: Option<RunStage>,
    artifacts: Vec<(barge::run::OutputStatus, &'static [u8])>,
    fetch_fault: Option<FetchFault>,
    signal_marker: Option<PathBuf>,
}

#[derive(Clone, Copy)]
enum FetchFault {
    Digest,
    Size,
    Transport,
}

impl Fake {
    fn new(script: Script) -> Self {
        Self {
            script,
            source_mode: None,
            output: Vec::new(),
            log: None,
            requests: RefCell::default(),
            fetched: Cell::new(0),
            called: AtomicBool::new(false),
            reported_start: AtomicBool::new(false),
            toolchain: Some("rustc 1.100.0"),
            image: None,
            failed_stage: None,
            artifacts: Vec::new(),
            fetch_fault: None,
            signal_marker: None,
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
        self.called.store(true, Ordering::SeqCst);
        let mut outcome = match &self.script {
            Script::Finish(outcome) => outcome.clone(),
            Script::Unconfirmed => {
                events(Event::Stage(RunStage::Running));
                return Err(
                    "outcome of remote run 0123 is unconfirmed after connection loss".to_owned(),
                );
            }
            Script::UntilCancelled { started } => {
                if *started {
                    events(Event::Stage(RunStage::Running));
                    self.reported_start.store(true, Ordering::SeqCst);
                    if let Some(marker) = &self.signal_marker {
                        std::fs::write(marker, "running").unwrap();
                    }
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
            toolchain: self.toolchain.map(str::to_owned),
            command: request.command.clone(),
            cwd: request.cwd.clone(),
            started_ms: 1,
            finished_ms: 2,
            waking_ms: Some(4_100),
            outcome,
            failed_stage: self.failed_stage,
            log: LogRef {
                digest: digest(&self.retained()),
                location: LOG.to_owned(),
            },
            area: None,
            outputs: request
                .outputs
                .iter()
                .zip(&self.artifacts)
                .map(|(spec, (status, bytes))| {
                    let collected = *status == barge::run::OutputStatus::Collected;
                    barge::run::OutputRecord {
                        path: spec.path.clone(),
                        status: *status,
                        sha256: collected.then(|| digest(bytes)),
                        bytes: collected.then_some(bytes.len() as u64),
                    }
                })
                .collect(),
            source_mode: self.source_mode,
            image: self.image.map(str::to_owned),
            mode: None,
            labels: Vec::new(),
        })
    }

    fn fetch_log(&self, log: &LogRef) -> Result<Vec<u8>, String> {
        assert_eq!(log.location, LOG);
        self.fetched.set(self.fetched.get() + 1);
        Ok(self.retained())
    }

    fn fetch_output(
        &self,
        log: &LogRef,
        path: &str,
        destination: &Path,
    ) -> Result<barge_machine::FetchedOutput, String> {
        assert_eq!(log.location, LOG);
        if let Some(marker) = &self.signal_marker {
            std::fs::write(marker, "fetching").unwrap();
            let limit = Instant::now() + Duration::from_secs(20);
            while crate::process::received_signal().is_none() {
                assert!(Instant::now() < limit, "signal did not arrive during fetch");
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        let requests = self.requests.borrow();
        let index = requests
            .last()
            .unwrap()
            .0
            .outputs
            .iter()
            .position(|item| item.path == path)
            .unwrap();
        let (status, bytes) = self.artifacts[index];
        assert_eq!(status, barge::run::OutputStatus::Collected);
        std::fs::write(destination, bytes).unwrap();
        let mut fetched = barge_machine::FetchedOutput {
            index,
            bytes: bytes.len() as u64,
            sha256: digest(bytes),
        };
        match self.fetch_fault.filter(|_| index == 1) {
            Some(FetchFault::Digest) => fetched.sha256 = digest(b"other"),
            Some(FetchFault::Size) => fetched.bytes += 1,
            Some(FetchFault::Transport) => return Err("transfer failed".to_owned()),
            None => {}
        }
        Ok(fetched)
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
    transport: &'a Fake,
    cwd: Option<PathBuf>,
    windows: Windows,
    interrupted: &'a (dyn Fn() -> Option<i32> + Sync),
    outer_ended: &'a (dyn Fn() -> bool + Sync),
    environment: Vec<(OsString, OsString)>,
    open_pool: Option<&'a dyn Fn() -> Result<Selected, String>>,
    output_store: Option<&'a dyn Fn() -> Result<Option<crate::store::Store>, String>>,
    probe: &'a dyn RemoteStateProbe,
    display_lock: Option<&'a dyn DisplayLock>,
    clock: &'a (dyn Fn() -> Instant + Sync),
    local_release: &'a dyn Fn() -> Result<String, String>,
}

impl<'a> Setup<'a> {
    fn new(transport: &'a Fake) -> Self {
        Self {
            transport,
            cwd: None,
            windows: Windows::default(),
            interrupted: &|| None,
            outer_ended: &|| false,
            environment: Vec::new(),
            open_pool: None,
            output_store: None,
            probe: &NoRemoteStateProbe,
            display_lock: None,
            clock: &Instant::now,
            local_release: &|| Ok(LOCAL_RELEASE.to_owned()),
        }
    }

    fn in_directory(mut self, cwd: &Path) -> Self {
        self.cwd = Some(cwd.to_path_buf());
        self
    }

    fn with_output_store(
        mut self,
        output_store: &'a dyn Fn() -> Result<Option<crate::store::Store>, String>,
    ) -> Self {
        self.output_store = Some(output_store);
        self
    }

    fn run(self, fixture: &Fixture, invocation: &Invocation) -> Ran {
        let selection = select(invocation, |name| {
            self.environment
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.clone())
        })
        .unwrap()
        .unwrap();
        self.run_selection(fixture, invocation, selection)
    }

    fn run_selection(
        self,
        fixture: &Fixture,
        invocation: &Invocation,
        selection: Selection,
    ) -> Ran {
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        let result = {
            let mut host = Host {
                cwd: self.cwd.clone().unwrap_or_else(|| fixture.repo.clone()),
                environment: self.environment,
                windows: self.windows,
                interrupted: self.interrupted,
                outer_ended: self.outer_ended,
                nested: false,
                open_pool: self.open_pool,
                output_store: self.output_store.unwrap_or(&|| Ok(None)),
                probe: Some(self.probe),
                display_lock: self.display_lock,
                clock: self.clock,
                transport: self.transport,
                local_release: self.local_release,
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
        constraint::parse(text)
            .unwrap()
            .platform
            .matches(&Platform {
                os: os.to_owned(),
                arch: arch.to_owned(),
            })
    };
    assert_eq!(
        constraint::parse("any").unwrap().platform,
        PlatformConstraint::Any
    );
    assert_eq!(
        constraint::parse("linux-any").unwrap().platform,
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
        "linux-",
        "-x86_64",
        "Linux-x86_64",
        "linux x86_64",
        "21",
        "any+dispaly",
    ] {
        let error = constraint::parse(text).unwrap_err();
        assert!(!error.is_empty(), "{text}");
    }
}

#[test]
fn platform_flag_uses_barges_grammar() {
    for value in [
        "linux-x86_64",
        "darwin-arm64",
        "macos-aarch64",
        "linux-any",
        "any-x86_64",
        "any-any",
        "any",
        "host",
        "host-host",
        "host-any",
        "any-host",
        "local",
        "linux",
        "darwin",
        "macos",
        "any+display",
        "linux+label=oxide",
    ] {
        let expected = constraint::parse(value).unwrap();
        let flag = invocation("check", &["--platform", value]);
        let selected = select(&flag, |_| None).unwrap();
        if expected == PlatformRequirement::default() {
            assert!(selected.is_none(), "{value}");
        } else {
            assert_eq!(selected.unwrap().platform.unwrap().1, expected, "{value}");
        }
    }
    for (value, expected) in [
        ("arm64", "any-arm64"),
        ("aarch64", "any-arm64"),
        ("x86_64", "any-x86_64"),
        ("amd64", "any-x86_64"),
    ] {
        let expected = constraint::parse(expected).unwrap();
        let flag = invocation("check", &["--platform", value]);
        let selected = select(&flag, |_| None).unwrap().unwrap();
        assert_eq!(selected.platform.unwrap().1, expected, "--platform {value}");
    }
    for value in ["unknown", "invalid", "any+dispaly", "any+image=oxide-rust"] {
        let flag = invocation("check", &["--platform", value]);
        let error = select(&flag, |_| None).unwrap_err();
        assert!(error.contains("--platform"), "{error}");
    }
}

fn fixture_lease(store: &Store, key: &SlotKey, admission: Admission<'_>) -> Lease {
    let mut waits = WaitAccounting::default();
    let Acquired::Lease(lease) = store
        .acquire_excluding(
            key,
            Profile::Quick,
            false,
            &std::collections::BTreeSet::new(),
            None,
            &mut waits,
            admission,
        )
        .unwrap()
    else {
        panic!("fixture slot was not granted");
    };
    lease
}

struct AvailableMemory<'a> {
    gib: u64,
    probed: Option<&'a AtomicBool>,
}

impl RemoteStateProbe for AvailableMemory<'_> {
    fn probe(&self, _: &str) -> RemoteLiveState {
        if let Some(probed) = self.probed {
            probed.store(true, Ordering::SeqCst);
        }
        RemoteLiveState::Awake {
            labels: Vec::new(),
            load: Some(RemoteLoad {
                mem_available_bytes: Some(self.gib << 30),
                ..RemoteLoad::default()
            }),
            run_capabilities: Vec::new(),
            run_images: Vec::new(),
            native_refusal: None,
        }
    }
}

#[test]
fn an_explicit_local_resolution_uses_ordinary_admission() {
    let fixture = Fixture::new();
    let (store, _) = init_lease_fixture(&fixture.root, 1 << 30, 1);
    fixture.machine(&host_platform());
    let fake = Fake::exits(0);
    let opened = Cell::new(false);
    let open = || {
        opened.set(true);
        removable::select(store.clone())
    };
    let start = Instant::now();
    let deadline = start + WAIT_SLICE;
    let polls = AtomicUsize::new(0);
    let clock = || {
        if polls.fetch_add(1, Ordering::SeqCst) >= 2 {
            deadline
        } else {
            start
        }
    };
    let mut setup = Setup::new(&fake);
    setup.open_pool = Some(&open);
    setup.windows.admission = Some(deadline);
    setup.clock = &clock;

    // The CLI normally handles `local` before dispatch. Exercise Barge's
    // unreserved result with the ordinary pool-opening callback available.
    let ran = setup.run_selection(
        &fixture,
        &invocation("check", &["--platform", "local"]),
        Selection {
            platform: Some(("local".to_owned(), PlatformRequirement::default())),
            run_result: None,
            exec: None,
        },
    );
    assert!(
        matches!(
            ran.result,
            Ok(Dispatch::Local(LocalDispatch {
                record: None,
                reserved: None,
                display: None,
                ..
            }))
        ),
        "{:?}",
        ran.result
    );
    assert!(!opened.get());
    assert!(fake.requests.borrow().is_empty());
    let (active, state) = permit_snapshot(&store);
    assert_eq!(active, 0);
    assert!(state.tickets.is_empty());
}

#[test]
fn a_free_remote_wins_before_a_free_host_permit_and_explains_why() {
    let fixture = Fixture::new();
    let (store, _) = init_lease_fixture(&fixture.root, 1 << 30, 1);
    let platform = host_platform();
    fixture.machine(&platform);
    let fake = Fake::exits(0);
    let open = || panic!("a free remote should win before the pool opens");
    let mut setup = Setup::new(&fake);
    setup.open_pool = Some(&open);
    setup.probe = &AvailableMemory {
        gib: 21,
        probed: None,
    };
    let ran = setup.run(&fixture, &invocation("check", &["--platform", &platform]));
    assert_eq!(ran.code(), 0);
    assert_eq!(ran.stderr.matches("oxide: placement: ").count(), 1);
    assert!(
        ran.stderr.contains("fake: 1 of 1 free, 21 GiB available"),
        "{}",
        ran.stderr
    );
    let (active, state) = permit_snapshot(&store);
    assert_eq!(active, 0);
    assert!(state.tickets.is_empty());
}

#[test]
fn a_full_matching_machine_yields_when_a_host_permit_frees() {
    let fixture = Fixture::new();
    let (store, key) = init_lease_fixture(&fixture.root, 1 << 30, 1);
    let platform = host_platform();
    fixture.machine(&platform);
    let remote = fixture.occupy();
    let lease = fixture_lease(&store, &key, Admission::Independent(None));
    let slot = lease.record_id();
    let held = Mutex::new(Some(lease));
    let fake = Fake::exits(0);
    let open = || removable::select(store.clone());
    let free_host = || {
        if !permit_snapshot(&store).1.tickets.is_empty() {
            if let Some(lease) = held.lock().unwrap().take() {
                store.release(lease, None).unwrap();
            }
        }
        None
    };
    let mut setup = Setup::new(&fake);
    setup.open_pool = Some(&open);
    setup.interrupted = &free_host;
    let ran = setup.run(&fixture, &invocation("check", &["--platform", &platform]));
    let Ok(Dispatch::Local(LocalDispatch {
        record: None,
        reserved: Some(reserved),
        display: None,
        ..
    })) = ran.result
    else {
        panic!("{:?}\n{}", ran.result, ran.stderr);
    };
    assert!(
        held.lock().unwrap().is_none(),
        "host freed after the waiter joined"
    );
    assert_eq!(ran.stderr.matches("oxide: placement: host").count(), 1);
    assert!(fake.requests.borrow().is_empty());
    let (active, before) = permit_snapshot(&store);
    assert_eq!(active, 1);
    assert_eq!(before.tickets.len(), 1);
    let lease = fixture_lease(
        &reserved.pool.store,
        &key,
        Admission::Reserved(&reserved.permit),
    );
    let (active, after) = permit_snapshot(&store);
    assert_eq!(lease.record_id(), slot);
    assert_eq!(active, 1);
    assert_eq!(
        before.next_id, after.next_id,
        "the slot reused the reservation's ticket"
    );
    assert!(after.tickets.is_empty());
    drop(reserved);
    assert_eq!(permit_snapshot(&store).0, 1);
    store.release(lease, None).unwrap();
    assert_eq!(permit_snapshot(&store).0, 0);
    fixture.barge.machine_return(remote.id()).unwrap();
}

#[test]
fn a_remote_slot_freeing_first_ends_the_host_wait() {
    let fixture = Fixture::new();
    let (store, key) = init_lease_fixture(&fixture.root, 1 << 30, 1);
    let platform = host_platform();
    fixture.machine(&platform);
    let remote = Mutex::new(Some(fixture.occupy()));
    let held = fixture_lease(&store, &key, Admission::Independent(None));
    let fake = Fake::exits(0);
    let open = || removable::select(store.clone());
    let free_remote = || {
        if !permit_snapshot(&store).1.tickets.is_empty() {
            if let Some(lease) = remote.lock().unwrap().take() {
                fixture.barge.machine_return(lease.id()).unwrap();
            }
        }
        None
    };
    let mut setup = Setup::new(&fake);
    setup.open_pool = Some(&open);
    setup.interrupted = &free_remote;
    let ran = setup.run(&fixture, &invocation("check", &["--platform", &platform]));
    assert_eq!(ran.code(), 0);
    assert!(
        remote.lock().unwrap().is_none(),
        "remote freed after the host waiter joined"
    );
    assert_eq!(fake.requests.borrow().len(), 1);
    assert_eq!(fixture.leases(), 0);
    let (active, state) = permit_snapshot(&store);
    assert_eq!(active, 1, "only the existing host build kept its permit");
    assert!(state.tickets.is_empty());
    store.release(held, None).unwrap();
}

#[test]
fn deadline_and_signal_release_placement_state() {
    let fixture = Fixture::new();
    let (store, key) = init_lease_fixture(&fixture.root, 1 << 30, 1);
    let command = invocation("check", &["--platform", "host"]);
    let fake = Fake::exits(0);
    let open = || removable::select(store.clone());
    let held = fixture_lease(&store, &key, Admission::Independent(None));
    let start = Instant::now();
    let deadline = start + Duration::from_secs(1);
    // Advance only after the real wait ticket exists. Git setup and host
    // load cannot use up this test's window before placement runs.
    let give_up = Instant::now() + Duration::from_secs(30);
    let expire_waiter = || {
        if permit_snapshot(&store).1.tickets.is_empty() {
            assert!(Instant::now() < give_up, "no host waiter appeared");
            start
        } else {
            deadline
        }
    };
    let mut setup = Setup::new(&fake);
    setup.open_pool = Some(&open);
    setup.windows.admission = Some(deadline);
    setup.clock = &expire_waiter;
    let ran = setup.run(&fixture, &command);
    assert_eq!(ran.code(), 124);
    let (active, state) = permit_snapshot(&store);
    assert_eq!(active, 1);
    assert!(state.tickets.is_empty());
    store.release(held, None).unwrap();

    // Let the admission window close after Barge grants the reservation.
    let give_up = Instant::now() + Duration::from_secs(30);
    let expire_grant = || {
        if permit_snapshot(&store).0 == 1 {
            deadline
        } else {
            assert!(Instant::now() < give_up, "no host reservation appeared");
            start
        }
    };
    let mut setup = Setup::new(&fake);
    setup.open_pool = Some(&open);
    setup.windows.admission = Some(deadline);
    setup.clock = &expire_grant;
    let ran = setup.run(&fixture, &command);
    assert_eq!(ran.code(), 124);
    let (active, state) = permit_snapshot(&store);
    assert_eq!(active, 0);
    assert!(state.tickets.is_empty());

    // Cancel after Barge has reserved the host, before the runner adopts it.
    let interrupt = || (permit_snapshot(&store).0 == 1).then_some(libc::SIGINT);
    let mut setup = Setup::new(&fake);
    setup.open_pool = Some(&open);
    setup.interrupted = &interrupt;
    let ran = setup.run(&fixture, &command);
    assert_eq!(ran.code(), 130);
    let (active, state) = permit_snapshot(&store);
    assert_eq!(active, 0);
    assert!(state.tickets.is_empty());
}

#[test]
fn a_live_state_denial_keeps_the_filter_detail() {
    let fixture = Fixture::new();
    fixture.targets(&serde_json::json!({
        "remote": [{"machine": "fake", "platform": FOREIGN, "max": 1, "min_available_gib": 8}]
    }));
    let fake = Fake::exits(0);
    let mut setup = Setup::new(&fake);
    let probed = AtomicBool::new(false);
    let start = Instant::now();
    let deadline = start + Duration::from_secs(1);
    let expire_filtered = || {
        if probed.load(Ordering::SeqCst) {
            deadline
        } else {
            start
        }
    };
    let probe = AvailableMemory {
        gib: 1,
        probed: Some(&probed),
    };
    setup.probe = &probe;
    setup.windows.admission = Some(deadline);
    setup.clock = &expire_filtered;
    let ran = setup.run(&fixture, &invocation("check", &["--platform", FOREIGN]));
    assert_eq!(ran.code(), 124);
    let wait_lines: Vec<&str> = ran
        .stderr
        .lines()
        .filter(|line| line.contains("waiting for a remote machine to qualify"))
        .collect();
    assert_eq!(wait_lines.len(), 1, "{}", ran.stderr);
    assert!(wait_lines[0].contains("fake"), "{}", ran.stderr);
    assert!(wait_lines[0].contains("1 GiB"), "{}", ran.stderr);
    assert!(wait_lines[0].contains("Ctrl-C cancels"), "{}", ran.stderr);
    assert!(ran.stderr.contains("were filtered"), "{}", ran.stderr);
    assert_eq!(ran.stderr.matches("oxide: placement: ").count(), 1);
}

/// A probe reporting an active seated user whose presence file named the real
/// preserving cause, with the compatibility `idle_monitor` activity source.
struct ActivePresence<'a> {
    presence: &'a str,
    probed: &'a AtomicBool,
}

impl RemoteStateProbe for ActivePresence<'_> {
    fn probe(&self, _: &str) -> RemoteLiveState {
        self.probed.store(true, Ordering::SeqCst);
        RemoteLiveState::Awake {
            labels: Vec::new(),
            load: Some(RemoteLoad {
                user_active: Some(true),
                user_active_source: UserActivitySource::IdleMonitor,
                presence_source: Some(self.presence.to_owned()),
                ..RemoteLoad::default()
            }),
            run_capabilities: Vec::new(),
            run_images: Vec::new(),
            native_refusal: None,
        }
    }
}

#[test]
fn a_user_active_wait_line_names_the_presence_source() {
    let fixture = Fixture::new();
    fixture.targets(&serde_json::json!({
        "remote": [{"machine": "fake", "platform": FOREIGN, "max": 1}]
    }));
    let fake = Fake::exits(0);
    let mut setup = Setup::new(&fake);
    let probed = AtomicBool::new(false);
    let start = Instant::now();
    let deadline = start + Duration::from_secs(1);
    let expire_filtered = || {
        if probed.load(Ordering::SeqCst) {
            deadline
        } else {
            start
        }
    };
    let probe = ActivePresence {
        presence: "inhibitor",
        probed: &probed,
    };
    setup.probe = &probe;
    setup.windows.admission = Some(deadline);
    setup.clock = &expire_filtered;
    let ran = setup.run(&fixture, &invocation("check", &["--platform", FOREIGN]));
    assert_eq!(ran.code(), 124);
    let wait_lines: Vec<&str> = ran
        .stderr
        .lines()
        .filter(|line| line.contains("waiting for a remote machine to qualify"))
        .collect();
    assert_eq!(wait_lines.len(), 1, "{}", ran.stderr);
    assert!(
        wait_lines[0].contains("user active, source: idle_monitor (presence: inhibitor)"),
        "{}",
        ran.stderr
    );
    assert!(ran.stderr.contains("were filtered"), "{}", ran.stderr);
    assert_eq!(ran.stderr.matches("oxide: placement: ").count(), 1);
}

/// A probe whose report changes mid-wait, so the filtered detail changes too.
struct ChangingMemory<'a> {
    polls: &'a AtomicUsize,
}

impl RemoteStateProbe for ChangingMemory<'_> {
    fn probe(&self, _: &str) -> RemoteLiveState {
        // Barge polls about ten times per 200 ms wait slice and each slice
        // reports its last outcome, so switch well past the first slices:
        // polls 0..SWITCH report 1 GiB free, later polls report 2 GiB. Both
        // stay under the 8 GiB floor, so the filtered wait line changes once
        // and then stays quiet through the remaining polls.
        let gib = if self.polls.fetch_add(1, Ordering::SeqCst) < 20 {
            1
        } else {
            2
        };
        RemoteLiveState::Awake {
            labels: Vec::new(),
            load: Some(RemoteLoad {
                mem_available_bytes: Some(gib << 30),
                ..RemoteLoad::default()
            }),
            run_capabilities: Vec::new(),
            run_images: Vec::new(),
            native_refusal: None,
        }
    }
}

#[test]
fn a_filtered_wait_reprints_only_when_the_reasons_change() {
    let fixture = Fixture::new();
    fixture.targets(&serde_json::json!({
        "remote": [{"machine": "fake", "platform": FOREIGN, "max": 1, "min_available_gib": 8}]
    }));
    let fake = Fake::exits(0);
    let mut setup = Setup::new(&fake);
    let polls = AtomicUsize::new(0);
    let start = Instant::now();
    let deadline = start + Duration::from_secs(1);
    // Let several wait slices poll past the probe's switch, then close
    // admission so the filtered denial expires instead of waiting out the
    // clock.
    let clock = || {
        if polls.load(Ordering::SeqCst) < 40 {
            start
        } else {
            deadline
        }
    };
    let probe = ChangingMemory { polls: &polls };
    setup.probe = &probe;
    setup.windows.admission = Some(deadline);
    setup.clock = &clock;
    let ran = setup.run(&fixture, &invocation("check", &["--platform", FOREIGN]));
    assert_eq!(ran.code(), 124);
    let wait_lines: Vec<&str> = ran
        .stderr
        .lines()
        .filter(|line| line.contains("waiting for a remote machine to qualify"))
        .collect();
    assert_eq!(wait_lines.len(), 2, "{}", ran.stderr);
    assert!(
        wait_lines[0].contains("fake") && wait_lines[0].contains("1 GiB"),
        "{}",
        ran.stderr
    );
    assert!(
        wait_lines[1].contains("fake") && wait_lines[1].contains("2 GiB"),
        "{}",
        ran.stderr
    );
    assert!(
        wait_lines
            .iter()
            .all(|line| line.contains("Ctrl-C cancels")),
        "{}",
        ran.stderr
    );
    assert_eq!(ran.stderr.matches("oxide: placement: ").count(), 1);
}

#[test]
fn only_build_and_verification_commands_take_the_platform_flags() {
    for (command, rest) in [
        ("check", &["--platform", "linux-any"][..]),
        ("build", &["--platform", "linux-any"]),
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
            ("run", &[][..]),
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
            let refusal =
                if flag.starts_with("--platform") && matches!(command, "nextest" | "llvm-cov") {
                    "external subcommand"
                } else {
                    "is needed locally"
                };
            assert!(error.contains(refusal), "{command}: {error}");
        }
    }
    let error = parse_exec(&args(&["--run-result=r.json", "--", "make"])).unwrap_err();
    assert!(error.contains("is needed locally"), "{error}");
    assert!(crate::cli::refuse_unleased_platform("fmt", &args(&["--platform", "any"])).is_err());
    // A tool's own flag, and anything after `--`, is left alone.
    let tool = invocation("ndk", &["--platform", "21", "build"]);
    assert_eq!(tool.platform, None);
    assert_eq!(tool.cargo_args, args(&["ndk", "--platform", "21", "build"]));
    // Platform constraints, including bare architecture names, belong to Oxide.
    // Non-constraints such as the NDK API level above stay with the tool.
    for value in ["darwin", "linux", "host", "local", "arm64", "x86_64"] {
        let error = parse_leased("ndk", &args(&["--platform", value])).unwrap_err();
        assert!(error.contains("--platform"), "{value}: {error}");
        assert!(
            error.contains("external subcommand `ndk`"),
            "{value}: {error}"
        );
    }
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
fn platform_flag_and_run_result_environment_are_independent() {
    let variables = |name: &str| match name {
        RUN_RESULT_ENV => Some(OsString::from("/records/from-env.json")),
        _ => None,
    };
    let plain = invocation("check", &[]);
    assert!(select(&plain, |_| None).unwrap().is_none());
    assert!(select(&plain, |_| Some(OsString::new())).unwrap().is_none());
    let chosen = select(&plain, variables).unwrap().unwrap();
    assert!(chosen.platform.is_none());
    assert_eq!(
        chosen.run_result.unwrap(),
        PathBuf::from("/records/from-env.json")
    );
    assert!(select(&plain, |name| {
        (name == "OXIDE_PLATFORM").then(|| OsString::from("invalid platform"))
    })
    .unwrap()
    .is_none());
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
    let build = select(&invocation("build", &[]), variables)
        .unwrap()
        .unwrap();
    assert!(build.platform.is_none());
    assert_eq!(
        build.run_result,
        Some(PathBuf::from("/records/from-env.json"))
    );
    for ineligible in [invocation("run", &[]), invocation("nextest", &["list"])] {
        assert!(select(&ineligible, variables).unwrap().is_none());
    }
}

/// The local release most tests run with.
const LOCAL_RELEASE: &str = "1.100.0";

fn released(version: &str) -> impl Fn() -> Result<String, String> + '_ {
    move || Ok(version.to_owned())
}

fn unreadable(why: &str) -> impl Fn() -> Result<String, String> + '_ {
    move || Err(why.to_owned())
}

fn build_in(
    fixture: &Fixture,
    cwd: &str,
    invocation: &Invocation,
    variables: &[(&str, &str)],
) -> Result<RemoteCommand, String> {
    build_with(
        fixture,
        cwd,
        invocation,
        variables,
        &released(LOCAL_RELEASE),
    )
}

fn build_with(
    fixture: &Fixture,
    cwd: &str,
    invocation: &Invocation,
    variables: &[(&str, &str)],
    release: &dyn Fn() -> Result<String, String>,
) -> Result<RemoteCommand, String> {
    let variables = environment(variables);
    let snapshot = source::snapshot(&fixture.repo, Purpose::Platform).unwrap();
    let uploaded = source::Tree::new(&fixture.repo, &snapshot.tree);
    command::build(
        invocation,
        None,
        &Caller {
            root: &fixture.repo,
            cwd: &fixture.repo.join(cwd).canonicalize().unwrap(),
            environment: &variables,
            release,
            uploaded: &uploaded,
        },
    )
    .map_err(|error| error.to_string())
}

#[test]
fn the_remote_command_invokes_oxide_and_strips_host_flags() {
    let fixture = Fixture::new();
    let argv = |command: &str, rest: &[&str]| {
        build_in(&fixture, "", &invocation(command, rest), &[])
            .unwrap()
            .argv
    };
    assert_eq!(
        argv(
            "check",
            &[
                "--admission-budget",
                "30s",
                "--execution-budget",
                "90s",
                "--budget-events",
                "3",
                "--platform",
                FOREIGN,
                "--run-result",
                "result.json",
                "--workspace",
                "--locked",
            ]
        ),
        [
            "oxide",
            "check",
            "--profile",
            "quick",
            "--workspace",
            "--locked"
        ]
    );
    assert_eq!(
        argv("test", &["--no-dep-debug", "--", "--test-threads=1"]),
        [
            "oxide",
            "test",
            "--profile",
            "quick",
            "--no-dep-debug",
            "--",
            "--test-threads=1"
        ]
    );
    assert_eq!(
        argv("check", &["--release"]),
        ["oxide", "check", "--profile", "release"]
    );
    assert_eq!(
        argv("check", &["--profile", "release", "--workspace"]),
        ["oxide", "check", "--profile", "release", "--workspace"]
    );
    assert_eq!(
        argv("clippy", &["--profile", "debug", "--", "-D", "warnings"]),
        [
            "oxide",
            "clippy",
            "--profile",
            "debug",
            "--",
            "-D",
            "warnings"
        ]
    );
    assert_eq!(
        argv(
            "nextest",
            &[
                "run",
                "--platform",
                FOREIGN,
                "--run-result",
                "result.json",
                "-E",
                "all()",
            ]
        ),
        ["oxide", "nextest", "run", "-E", "all()"]
    );
    assert_eq!(
        argv(
            "nextest",
            &["run", "--no-dep-debug", "-E", "all()", "--", "--nocapture"]
        ),
        [
            "oxide",
            "nextest",
            "run",
            "-E",
            "all()",
            "--no-dep-debug",
            "--",
            "--nocapture"
        ]
    );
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
            ("RUSTFLAGS", "-D warnings"),
            ("RUSTUP_TOOLCHAIN", "1.100.0"),
        ])
    );
    for omitted in [
        "CARGO_TARGET_DIR",
        "CARGO_BUILD_BUILD_DIR",
        "CARGO_HOME",
        "CARGO_PROFILE_DEV_DEBUG",
        "CARGO_PROFILE_DEV_BUILD_OVERRIDE_DEBUG",
        "RUSTC_WRAPPER",
    ] {
        assert!(!quick.env.contains_key(omitted), "{omitted}");
    }
    // Release leaves the caller's dev settings alone, as it does locally.
    let release = build_in(
        &fixture,
        "",
        &invocation("check", &["--release"]),
        &variables,
    )
    .unwrap();
    assert_eq!(release.env["CARGO_PROFILE_DEV_DEBUG"], "full");
    assert!(!release.env.contains_key("RUSTC_WRAPPER"));
}

#[test]
fn an_unpinned_checkout_names_the_local_release() {
    let fixture = Fixture::new();
    // The release, without the host triple a machine cannot use.
    let sent = build_in(&fixture, "", &invocation("check", &[]), &[]).unwrap();
    assert_eq!(sent.env["RUSTUP_TOOLCHAIN"], "1.100.0");
    assert_eq!(sent.note, None);
    let sent = build_with(
        &fixture,
        "",
        &invocation("check", &[]),
        &[],
        &released("1.101.2"),
    )
    .unwrap();
    assert_eq!(sent.env["RUSTUP_TOOLCHAIN"], "1.101.2");
    // An empty caller variable names nothing, so the release replaces it.
    let sent = build_in(
        &fixture,
        "",
        &invocation("check", &[]),
        &[("RUSTUP_TOOLCHAIN", "")],
    )
    .unwrap();
    assert_eq!(sent.env["RUSTUP_TOOLCHAIN"], "1.100.0");
}

#[test]
fn a_pinned_checkout_or_a_named_toolchain_is_left_alone() {
    // The release is never read here: this one fails the test if it is.
    let unread = || -> Result<String, String> { panic!("the release is read only when needed") };
    for file in ["rust-toolchain.toml", "rust-toolchain"] {
        let fixture = Fixture::new();
        fixture.write(file, "[toolchain]\nchannel = \"1.99.0\"\n");
        let sent = build_with(&fixture, "", &invocation("check", &[]), &[], &unread).unwrap();
        assert!(!sent.env.contains_key("RUSTUP_TOOLCHAIN"), "{file}");
        assert_eq!(sent.note, None, "{file}");
    }
    let fixture = Fixture::new();
    let sent = build_with(
        &fixture,
        "",
        &invocation("check", &[]),
        &[("RUSTUP_TOOLCHAIN", "stable")],
        &unread,
    )
    .unwrap();
    assert_eq!(sent.env["RUSTUP_TOOLCHAIN"], "stable");
    assert_eq!(sent.note, None);
}

#[test]
fn a_local_toolchain_that_is_not_a_release_sends_nothing_and_says_why() {
    let fixture = Fixture::new();
    for why in [
        "the local compiler rustc 1.102.0-nightly (1a2b3c4d5 2026-12-01) is not a release",
        "the active toolchain my-linked is not an official release",
        "the local rustc version cannot be read",
    ] {
        let sent = build_with(
            &fixture,
            "",
            &invocation("check", &[]),
            &[],
            &unreadable(why),
        )
        .unwrap();
        assert!(!sent.env.contains_key("RUSTUP_TOOLCHAIN"), "{why}");
        assert_eq!(
            sent.note.as_deref(),
            Some(
                format!(
                    "--platform sent no RUSTUP_TOOLCHAIN: {why}; the machine's default applies"
                )
                .as_str()
            )
        );
    }
}

/// Only an official release names the local toolchain. A linked toolchain can
/// report a plain release, so the active name decides.
#[test]
fn only_an_official_release_names_the_local_toolchain() {
    let host = "host: aarch64-apple-darwin";
    let official =
        |active: &str| record::release_of("rustc 1.100.0 (0ef1bc386 2026-11-09)", host, active);
    assert_eq!(official("1.100.0-aarch64-apple-darwin").unwrap(), "1.100.0");
    assert_eq!(official("stable-aarch64-apple-darwin").unwrap(), "1.100.0");
    assert!(official("my-linked").unwrap_err().contains("my-linked"));
    assert!(official("1.100.0").is_err(), "no host triple");
    assert!(
        official("1.99.0-aarch64-apple-darwin").is_err(),
        "name and compiler disagree"
    );
    assert!(
        official("1.100.0-x86_64-apple-darwin").is_err(),
        "another host's triple"
    );
    assert!(official("nightly-aarch64-apple-darwin").is_err());
    assert!(record::release_of(
        "rustc 1.102.0-nightly (1a2b3c4d5 2026-12-01)",
        host,
        "nightly-aarch64-apple-darwin"
    )
    .is_err());
    assert!(record::release_of("cargo 1.100.0", host, "1.100.0-aarch64-apple-darwin").is_err());
    assert!(
        record::release_of(
            "rustc 1.100.0 (abc)",
            "release: 1.100.0",
            "1.100.0-aarch64-apple-darwin"
        )
        .is_err(),
        "no host line"
    );
}

/// One script serves as `rustc` or `rustup`, chosen by the name it runs under.
const FAKE_TOOLS: &str = "#!/bin/sh
case \"$(basename \"$0\")\" in
  rustc)
    case \"$1\" in
      --version) echo \"rustc 1.100.0 (fake 2026-11-09)\" ;;
      -vV) printf 'rustc 1.100.0 (fake 2026-11-09)\\nhost: aarch64-apple-darwin\\n' ;;
    esac ;;
  rustup) echo \"1.100.0-aarch64-apple-darwin (default)\" ;;
esac
";

/// A compiler outside rustup that reports a plain release.
const CUSTOM_RUSTC: &str = "#!/bin/sh
case \"$1\" in
  --version) echo \"rustc 1.100.0 (custom 2026-11-09)\" ;;
  -vV) printf 'rustc 1.100.0 (custom 2026-11-09)\\nhost: aarch64-apple-darwin\\n' ;;
esac
";

fn write_tool(path: &Path, script: &str) {
    std::fs::write(path, script).unwrap();
    std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
}

/// The local command finds `rustc` on PATH. A custom compiler there must not be
/// named as the official release that rustup reports, even when they agree.
#[test]
fn a_custom_rustc_on_path_is_not_named_even_when_rustup_names_an_official_release() {
    let fixture = Fixture::new();
    let proxy = fixture.root.join("proxy");
    std::fs::create_dir_all(&proxy).unwrap();
    write_tool(&proxy.join("rustup"), FAKE_TOOLS);
    // Rustup's proxy is the same file under the name `rustc`.
    std::fs::hard_link(proxy.join("rustup"), proxy.join("rustc")).unwrap();
    let path = std::env::join_paths([&proxy]).unwrap();
    assert_eq!(record::portable_release_on(Some(&path)).unwrap(), "1.100.0");

    let custom = fixture.root.join("custom");
    std::fs::create_dir_all(&custom).unwrap();
    write_tool(&custom.join("rustc"), CUSTOM_RUSTC);
    let path = std::env::join_paths([&custom, &proxy]).unwrap();
    let why = record::portable_release_on(Some(&path)).unwrap_err();
    assert!(why.contains("not rustup's proxy"), "{why}");
}

#[test]
fn a_remote_run_says_once_when_the_machine_is_not_told_a_toolchain() {
    let fixture = Fixture::new();
    fixture.machine(FOREIGN);
    let fake = Fake::exits(0);
    let nightly = unreadable(
        "the local compiler rustc 1.102.0-nightly (1a2b3c4d5 2026-12-01) is not a release",
    );
    let mut setup = Setup::new(&fake);
    setup.local_release = &nightly;
    setup
        .environment
        .push((OsString::from("OXIDE_VERBOSE"), OsString::from("1")));

    let ran = setup.run(&fixture, &invocation("check", &["--platform", FOREIGN]));

    assert_eq!(ran.code(), 0, "{}", ran.stderr);
    assert_eq!(
        ran.stderr.matches("sent no RUSTUP_TOOLCHAIN").count(),
        1,
        "{}",
        ran.stderr
    );
    let requests = fake.requests.borrow();
    assert!(!requests[0].0.env.contains_key("RUSTUP_TOOLCHAIN"));
    assert!(
        ran.stderr.contains("toolchain checkout or machine default"),
        "{}",
        ran.stderr
    );
}

/// The record names the request's toolchain, whether the machine's compiler
/// probe succeeded or failed.
#[test]
fn a_remote_record_names_the_toolchain_the_request_asked_for() {
    let cases: [(
        Option<&str>,
        Option<&str>,
        serde_json::Value,
        serde_json::Value,
    ); 3] = [
        (
            Some("stable"),
            Some("rustc 1.100.0"),
            serde_json::json!("stable"),
            serde_json::json!("rustc 1.100.0"),
        ),
        (
            None,
            Some("rustc 1.100.0"),
            serde_json::json!("1.100.0"),
            serde_json::json!("rustc 1.100.0"),
        ),
        (
            None,
            None,
            serde_json::json!("1.100.0"),
            serde_json::Value::Null,
        ),
    ];
    for (named, reported, requested, observed) in cases {
        let fixture = Fixture::new();
        fixture.machine(FOREIGN);
        let mut fake = if reported.is_some() {
            Fake::exits(0)
        } else {
            Fake::new(Script::Finish(RunOutcome::Infrastructure {
                stage: RunStage::Toolchain,
                reason: "toolchain setup failed".to_owned(),
            }))
        };
        fake.toolchain = reported;
        let record = fixture.root.join("result.json");
        let mut setup = Setup::new(&fake);
        if let Some(name) = named {
            setup.environment = environment(&[("RUSTUP_TOOLCHAIN", name)]);
        }

        let ran = setup.run(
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

        assert!(ran.result.is_ok(), "{}", ran.stderr);
        let json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&record).unwrap()).unwrap();
        assert_eq!(
            json["requested_toolchain"], requested,
            "{named:?}/{reported:?}"
        );
        assert_eq!(json["toolchain"], observed, "{named:?}/{reported:?}");
        // The record still reads back as Barge's result.
        assert_eq!(recorded(&record).toolchain, reported.map(str::to_owned));
    }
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
        Some("../../member/Cargo.toml".to_owned())
    );
    // A subdirectory selects its package, as Cargo does there.
    assert_eq!(manifest("member/src", &[]), None);
    assert_eq!(manifest("src", &[]), None);
    assert_eq!(manifest("", &[]), None);

    std::fs::write(fixture.root.join("Cargo.toml"), "").unwrap();
    let outside = fixture.root.join("Cargo.toml");
    let refused = |rest: &[&str], variables: &[(&str, &str)]| {
        build_in(&fixture, "", &invocation("test", rest), variables).unwrap_err()
    };
    let error = refused(&["--manifest-path", outside.to_str().unwrap()], &[]);
    assert!(error.contains("outside the checkout"), "{error}");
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
    // The stray manifest above the checkout would make Cargo refuse every later
    // build, as it would any command run in that tree.
    std::fs::remove_file(&outside).unwrap();

    fixture.write("member/.cargo/config.toml", "");
    build_in(&fixture, "member", &invocation("check", &[]), &[]).unwrap();
    let error = build_in(&fixture, "", &invocation("clippy", &["--fix"]), &[]).unwrap_err();
    assert!(error.contains("--fix"), "{error}");
    let uploaded = source::Tree::new(&fixture.repo, "HEAD");
    let error = command::build(
        &invocation("check", &[]),
        None,
        &Caller {
            root: &fixture.repo,
            cwd: &fixture.root,
            environment: &[],
            release: &unreadable("the local rustc version cannot be read"),
            uploaded: &uploaded,
        },
    )
    .unwrap_err();
    let error = error.to_string();
    assert!(error.contains("outside the checkout"), "{error}");
}

/// The machine starts at the root, so every path Cargo or nextest would
/// resolve from a subdirectory has to name the same file from there.
#[test]
fn subdirectory_paths_keep_their_meaning_at_the_root() {
    let fixture = Fixture::new();
    fixture.write(
        "member/Cargo.toml",
        "[package]\nname = \"member\"\nversion = \"0.0.0\"\n",
    );
    fixture.write("member/src/lib.rs", "");
    fixture.write("member/.config/nextest.toml", "");
    fixture.write(".config/nextest.toml", "");
    fixture.write("member/spec.json", "{}");
    let nextest = |rest: &[&str], variables: &[(&str, &str)]| {
        let mut given = vec!["run"];
        given.extend_from_slice(rest);
        build_in(
            &fixture,
            "member",
            &invocation("nextest", &given),
            variables,
        )
    };
    // The value that follows `flag` in the command the machine runs.
    let sent = |rest: &[&str], flag: &str| {
        let argv = nextest(rest, &[]).unwrap().argv;
        let at = argv.iter().position(|argument| argument == flag).unwrap();
        argv[at + 1].clone()
    };
    for flag in [
        "--archive-file",
        "--binaries-metadata",
        "--build-dir-remap",
        "--cargo-metadata",
        "--config-file",
        "--extract-to",
        "--target-dir-remap",
        "--user-config-file",
        "--workspace-remap",
        "--lockfile-path",
    ] {
        let value = ".config/nextest.toml";
        let expected = "../member/.config/nextest.toml";
        assert_eq!(sent(&[flag, value], flag), expected, "{flag}");
        let inline = format!("{flag}={value}");
        assert_eq!(sent(&[&inline], flag), expected, "{inline}");
    }
    // Existing or not, above or below, relative or absolute.
    assert_eq!(
        sent(&["--extract-to", "out/new"], "--extract-to"),
        "../member/out/new"
    );
    assert_eq!(
        sent(
            &["--config-file", "../.config/nextest.toml"],
            "--config-file"
        ),
        "../.config/nextest.toml"
    );
    assert_eq!(
        sent(&["--workspace-remap", ".."], "--workspace-remap"),
        "../."
    );
    let absolute = fixture.repo.join("member/spec.json").display().to_string();
    assert_eq!(
        sent(&["--config-file", &absolute], "--config-file"),
        "../member/spec.json"
    );
    assert_eq!(
        sent(&["--user-config-file", "none"], "--user-config-file"),
        "none"
    );
    // Cargo's short `-m`, which nextest does not take.
    for command in ["check", "clippy", "test"] {
        for short in [
            &["-m", "../Cargo.toml"][..],
            &["-m../Cargo.toml"],
            &["-m=../Cargo.toml"],
            &["-qm", "../Cargo.toml"],
        ] {
            let argv = build_in(&fixture, "member", &invocation(command, short), &[])
                .unwrap()
                .argv;
            let manifests: Vec<_> = argv
                .iter()
                .enumerate()
                .filter(|(_, argument)| *argument == "--manifest-path")
                .map(|(at, _)| argv[at + 1].as_str())
                .collect();
            assert_eq!(manifests, ["../Cargo.toml"], "{short:?}: {argv:?}");
        }
    }
    assert_eq!(
        sent(&["--target", "spec.json"], "--target"),
        "../member/spec.json"
    );
    assert_eq!(
        sent(&["--target", "x86_64-unknown-linux-gnu"], "--target"),
        "x86_64-unknown-linux-gnu"
    );
    let command = nextest(&[], &[("CARGO_BUILD_TARGET", "spec.json")]).unwrap();
    assert_eq!(command.env["CARGO_BUILD_TARGET"], "../member/spec.json");

    // A path that leaves the checkout cannot be rewritten.
    for rest in [
        &["--archive-file", "../../archive.tar.zst"][..],
        &["--extract-to=/opt/extract"],
        &["--manifest-path", "/srv/other/Cargo.toml"],
    ] {
        let error = nextest(rest, &[]).unwrap_err();
        assert!(error.contains("outside the checkout"), "{rest:?}: {error}");
    }
    for rerun in [
        &["--rerun", "latest"][..],
        &["--rerun=latest"],
        &["-Rlatest"],
    ] {
        let error = nextest(rerun, &[]).unwrap_err();
        assert!(error.contains("--rerun"), "{rerun:?}: {error}");
    }
    for config in [
        "paths=['vendor']",
        "source.vendor.directory='vendor'",
        "env.DATA.value='data'",
    ] {
        assert_eq!(sent(&["--config", config], "--config"), config);
    }
    for config in [
        "profile.dev.debug=0",
        "build.jobs=4",
        "net.offline=true",
        "term.verbose=true",
        "build.rustflags=['-Dwarnings']",
        "target.x86_64-unknown-linux-gnu.rustflags=['-Dwarnings']",
    ] {
        assert_eq!(sent(&["--config", config], "--config"), config);
    }
}

#[test]
fn any_path_only_this_host_has_is_refused() {
    let fixture = Fixture::new();
    for (name, value) in [
        ("RUSTFLAGS", "-L/usr/lib/llvm-18/lib"),
        ("RUSTFLAGS", "-L native=/opt/sdk/lib"),
        ("RUSTFLAGS", "-C linker=/opt/toolchain/bin/clang"),
        ("RUSTFLAGS", "-Clink-arg=-Wl,-rpath,/nix/store/abc/lib"),
        ("RUSTFLAGS", "-C link-arg=--sysroot=/srv/sysroot"),
        ("RUSTFLAGS", "-Clink-args=-isystem/usr/include"),
        ("RUSTFLAGS", "--remap-path-prefix /home/ci=."),
        ("RUSTFLAGS", "-L../sibling/lib"),
        ("RUSTFLAGS", "@/etc/rustc-args"),
        ("CARGO_ENCODED_RUSTFLAGS", "-L\u{1f}/mnt/libs"),
        ("RUSTDOCFLAGS", "--html-in-header ~/header.html"),
        ("RUSTDOCFLAGS", "--html-in-header ~builder/header.html"),
        ("RUSTDOCFLAGS", "--index-page=file:///srv/index.md"),
        ("CARGO_PROFILE_RELEASE_SPLIT_DEBUGINFO", "/tmp"),
        ("RUSTUP_TOOLCHAIN", "/opt/rust/custom"),
        ("CARGO_BUILD_TARGET", "/opt/specs/board.json"),
    ] {
        let error =
            build_in(&fixture, "", &invocation("check", &[]), &[(name, value)]).unwrap_err();
        assert!(
            error.contains("local path") && error.contains(name),
            "{name}={value}: {error}"
        );
    }
    for rest in [
        &[
            "--config",
            "target.x86_64-unknown-linux-gnu.linker=\"/usr/bin/mold\"",
        ][..],
        &["--config=build.rustflags=['-L', '/usr/local/lib']"],
        &["--config", "source.mirror.local-registry='/srv/registry'"],
        &["--config", "paths=['../sibling']"],
        &["--config", "registries.mine.index='file:///srv/index'"],
        &["--target", "/opt/specs/board.json"],
        &["--package", "path+file:///srv/crate#1.0.0"],
        &["--", "--logfile=/var/log/test.log"],
    ] {
        let error = build_in(&fixture, "", &invocation("test", rest), &[]).unwrap_err();
        assert!(
            error.contains("local path") || error.contains("outside the checkout"),
            "{rest:?}: {error}"
        );
    }
    // Nothing here names a place on this host.
    let variables = [
        (
            "RUSTFLAGS",
            "-D warnings -Lnative=vendor/lib --cfg feature=\"a/b\"",
        ),
        (
            "RUSTDOCFLAGS",
            "--extern-html-root-url serde=https://docs.rs/serde",
        ),
        (
            "CARGO_ENCODED_RUSTFLAGS",
            "-Dwarnings\u{1f}-Cdebug-assertions",
        ),
    ];
    for (command, rest) in [
        (
            "check",
            &["--features", "dep/feature", "-Fother/feature"][..],
        ),
        (
            "check",
            &[
                "--config",
                "registries.mine.index='sparse+https://example.test/i/'",
            ],
        ),
        ("test", &["--", "module::test", "--skip", "range 1..2"]),
        ("nextest", &["run", "-E", "test(/^parse/) & binary(/cli/)"]),
        (
            "nextest",
            &["run", "-Etest(/x/)", "--filterset=binary(/y/)"],
        ),
    ] {
        build_in(&fixture, "", &invocation(command, rest), &variables)
            .unwrap_or_else(|error| panic!("{rest:?}: {error}"));
    }
}

/// Apply the snapshot's patch to a fresh checkout of its base, as the machine
/// does, and check that it produces the expected tree.
fn reproduces(fixture: &Fixture, snapshot: &source::Snapshot) {
    let copy = fixture.root.join("machine");
    let _ = std::fs::remove_dir_all(&copy);
    Fixture::git_in(
        &fixture.root,
        &["clone", "--quiet", "--no-checkout", "repo", "machine"],
    );
    Fixture::git_in(&copy, &["checkout", "--quiet", "--detach", &snapshot.base]);
    if let Some(patch) = &snapshot.patch {
        Fixture::git_in(&copy, &["apply", "--index", patch.path.to_str().unwrap()]);
    }
    assert_eq!(Fixture::git_in(&copy, &["write-tree"]), snapshot.tree);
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
    for (patch_path, expected) in [
        ("hidden.txt", "edited behind the index"),
        ("staged.txt", "staged then edited"),
    ] {
        assert_eq!(
            fixture.git(&[
                "cat-file",
                "blob",
                &format!("{}:{patch_path}", snapshot.tree)
            ]),
            expected
        );
    }
    let patch = snapshot.patch.as_ref().unwrap();
    assert_eq!(patch.digest, digest(&std::fs::read(&patch.path).unwrap()));
    reproduces(&fixture, &snapshot);
    let patch_path = patch.path.clone();
    drop(snapshot);
    assert!(!patch_path.exists(), "the patch outlived its snapshot");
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
    assert!(
        gitlink.starts_with(&format!("refused --platform {FOREIGN}:")),
        "{gitlink}"
    );
    assert!(
        gitlink.contains("submodule vendor is not initialised"),
        "{gitlink}"
    );
    let attribute = refusal(&|fixture| {
        fixture.write(".gitattributes", "*.big filter=lfs\n");
        fixture.write("asset.big", "bytes");
    });
    assert!(
        attribute.starts_with(&format!("refused --platform {FOREIGN}:")),
        "{attribute}"
    );
    assert!(attribute.contains("Git LFS (asset.big)"), "{attribute}");
    let pointer = refusal(&|fixture| {
        fixture.write(
            "pointer.dat",
            "version https://git-lfs.github.com/spec/v1\noid sha256:00\nsize 1\n",
        );
    });
    assert!(
        pointer.starts_with(&format!("refused --platform {FOREIGN}:")),
        "{pointer}"
    );
    assert!(pointer.contains("Git LFS (pointer.dat)"), "{pointer}");
    // Mentioning the pointer line is not a pointer.
    let fixture = Fixture::new();
    fixture.write(
        "notes.md",
        "A pointer starts `version https://git-lfs.github.com/spec/v1`.\n",
    );
    source::snapshot(&fixture.repo, Purpose::Platform).unwrap();
    // A `.gitmodules` that names no gitlink has no submodule to check out.
    let fixture = Fixture::new();
    fixture.write(".gitmodules", "");
    let snapshot = source::snapshot(&fixture.repo, Purpose::Platform).unwrap();
    assert!(!snapshot.submodules);
}

/// Commit a submodule named `name` inside the repository at `repo`, built from
/// its own sibling repository, and commit the gitlink there.
fn add_submodule(fixture: &Fixture, repo: &Path, name: &str) -> PathBuf {
    let source = fixture.root.join(format!("{name}-source"));
    std::fs::create_dir_all(&source).unwrap();
    Fixture::git_in(&source, &["init", "--quiet", "--initial-branch=main"]);
    std::fs::write(source.join("lib.rs"), format!("pub fn {name}() {{}}\n")).unwrap();
    Fixture::git_in(&source, &["add", "-A"]);
    Fixture::git_in(&source, &["commit", "--quiet", "-m", "submodule"]);
    Fixture::git_in(
        repo,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "--quiet",
            source.to_str().unwrap(),
            name,
        ],
    );
    Fixture::git_in(repo, &["commit", "--quiet", "-m", "add submodule"]);
    repo.join(name)
}

/// The refusal a remote run gets when `prepare` leaves the checkout's
/// submodules unfit to travel. Nothing reaches the machine.
fn submodule_refusal(prepare: &dyn Fn(&Fixture)) -> String {
    let fixture = Fixture::new();
    prepare(&fixture);
    fixture.machine(FOREIGN);
    let fake = Fake::exits(0);
    let ran = Setup::new(&fake).run(&fixture, &invocation("check", &["--platform", FOREIGN]));
    assert!(fake.requests.borrow().is_empty());
    assert_eq!(fixture.leases(), 0);
    ran.result.unwrap_err()
}

#[test]
fn a_clean_submodule_at_its_recorded_commit_travels_as_checkout() {
    let fixture = Fixture::new();
    add_submodule(&fixture, &fixture.repo, "vendor");
    let fake = Fake::exits(0);
    fixture.machine(FOREIGN);
    let ran = Setup::new(&fake).run(&fixture, &invocation("check", &["--platform", FOREIGN]));
    assert_eq!(ran.code(), 0, "{}", ran.stderr);
    let requests = fake.requests.borrow();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].0.submodules, Some(SubmoduleMode::Checkout));
}

#[test]
fn a_tree_without_submodules_sends_no_submodule_mode() {
    let fixture = Fixture::new();
    let fake = Fake::exits(0);
    fixture.machine(FOREIGN);
    let ran = Setup::new(&fake).run(&fixture, &invocation("check", &["--platform", FOREIGN]));
    assert_eq!(ran.code(), 0, "{}", ran.stderr);
    assert_eq!(fake.requests.borrow()[0].0.submodules, None);
}

#[test]
fn a_submodule_unfit_to_travel_refuses_before_barge() {
    let uninitialised = submodule_refusal(&|fixture| {
        let head = fixture.git(&["rev-parse", "HEAD"]);
        std::fs::create_dir(fixture.repo.join("vendor")).unwrap();
        fixture.git(&[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{head},vendor"),
        ]);
    });
    assert!(
        uninitialised.starts_with(&format!("refused --platform {FOREIGN}:")),
        "{uninitialised}"
    );
    assert!(
        uninitialised.contains("submodule vendor is not initialised"),
        "{uninitialised}"
    );

    let dirty = submodule_refusal(&|fixture| {
        let vendor = add_submodule(fixture, &fixture.repo, "vendor");
        std::fs::write(vendor.join("draft.rs"), "pub fn draft() {}\n").unwrap();
    });
    assert!(
        dirty.contains("submodule vendor has uncommitted changes"),
        "{dirty}"
    );

    let moved = submodule_refusal(&|fixture| {
        let vendor = add_submodule(fixture, &fixture.repo, "vendor");
        std::fs::write(vendor.join("lib.rs"), "pub fn moved() {}\n").unwrap();
        Fixture::git_in(&vendor, &["commit", "--quiet", "-am", "moved"]);
    });
    assert!(
        moved.contains("submodule vendor is not at its recorded commit"),
        "{moved}"
    );

    // A submodule inside a submodule is checked by the same rules, by its
    // path from the top checkout.
    let nested = submodule_refusal(&|fixture| {
        let vendor = add_submodule(fixture, &fixture.repo, "vendor");
        let inner = add_submodule(fixture, &vendor, "inner");
        std::fs::write(inner.join("draft.rs"), "pub fn draft() {}\n").unwrap();
        fixture.git(&["add", "vendor"]);
        fixture.git(&["commit", "--quiet", "-m", "record inner"]);
    });
    assert!(
        nested.contains("submodule vendor/inner has uncommitted changes"),
        "{nested}"
    );
}

#[test]
fn a_clean_nested_submodule_at_its_recorded_commit_travels() {
    let fixture = Fixture::new();
    let vendor = add_submodule(&fixture, &fixture.repo, "vendor");
    add_submodule(&fixture, &vendor, "inner");
    fixture.git(&["add", "vendor"]);
    fixture.git(&["commit", "--quiet", "-m", "record inner"]);
    let fake = Fake::exits(0);
    fixture.machine(FOREIGN);
    let ran = Setup::new(&fake).run(&fixture, &invocation("check", &["--platform", FOREIGN]));
    assert_eq!(ran.code(), 0, "{}", ran.stderr);
    assert_eq!(
        fake.requests.borrow()[0].0.submodules,
        Some(SubmoduleMode::Checkout)
    );
}

/// An embedded repository at `name`, committed, which `git add` records as a
/// gitlink the caller's index never named.
fn embedded_repository(fixture: &Fixture, name: &str) -> PathBuf {
    let path = fixture.repo.join(name);
    std::fs::create_dir_all(&path).unwrap();
    Fixture::git_in(&path, &["init", "--quiet", "--initial-branch=main"]);
    std::fs::write(path.join("lib.rs"), "pub fn vendored() {}\n").unwrap();
    Fixture::git_in(&path, &["add", "-A"]);
    Fixture::git_in(&path, &["commit", "--quiet", "-m", "vendored"]);
    path
}

#[test]
fn an_embedded_repository_that_add_records_is_checked_as_a_submodule() {
    // Clean and named in `.gitmodules`: it travels as a checkout.
    let fixture = Fixture::new();
    let vendor = embedded_repository(&fixture, "vendor");
    fixture.write(
        ".gitmodules",
        "[submodule \"vendor\"]\n\tpath = vendor\n\turl = https://example.test/vendor.git\n",
    );
    let fake = Fake::exits(0);
    fixture.machine(FOREIGN);
    let ran = Setup::new(&fake).run(&fixture, &invocation("check", &["--platform", FOREIGN]));
    assert_eq!(ran.code(), 0, "{}", ran.stderr);
    assert_eq!(
        fake.requests.borrow()[0].0.submodules,
        Some(SubmoduleMode::Checkout)
    );

    // Dirty: the untracked change inside it would not travel, so refuse.
    std::fs::write(vendor.join("draft.rs"), "pub fn draft() {}\n").unwrap();
    let error = source::snapshot(&fixture.repo, Purpose::Platform)
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("submodule vendor has uncommitted changes"),
        "{error}"
    );
}

#[test]
fn a_clean_embedded_repository_outside_gitmodules_refuses() {
    // Barge checks out only what `.gitmodules` names, so this cannot travel.
    let fixture = Fixture::new();
    embedded_repository(&fixture, "vendor");
    let error = source::snapshot(&fixture.repo, Purpose::Platform)
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("submodule vendor is not in .gitmodules"),
        "{error}"
    );
    // The evidence snapshot for a local run accepts it.
    source::snapshot(&fixture.repo, Purpose::Record).unwrap();
}

#[test]
fn a_free_remote_display_target_wins_and_the_host_is_the_fallback() {
    // A free remote display target beats an unlocked host display.
    let fixture = Fixture::new();
    fixture.targets(&serde_json::json!({
        "host": {"display": true},
        "remote": [{"machine": "fake", "platform": host_platform(), "max": 1, "capabilities": {"display": true}}]
    }));
    let fake = Fake::exits(0);
    let mut setup = Setup::new(&fake);
    setup.display_lock = Some(&FixedDisplayLock(LockState::Unlocked));
    let ran = setup.run(
        &fixture,
        &invocation("check", &["--platform", "any+display"]),
    );
    assert_eq!(ran.code(), 0, "{}", ran.stderr);
    assert_eq!(fake.requests.borrow().len(), 1);
    assert!(fake.requests.borrow()[0].0.needs.display);

    // With no remote display target, the unlocked host display takes it.
    let fixture = Fixture::new();
    fixture.targets(&serde_json::json!({
        "host": {"display": true},
        "remote": [{"machine": "fake", "platform": host_platform(), "max": 1}]
    }));
    let fake = Fake::exits(0);
    let mut setup = Setup::new(&fake);
    setup.display_lock = Some(&FixedDisplayLock(LockState::Unlocked));
    let Ok(Dispatch::Local(mut local)) = setup
        .run(
            &fixture,
            &invocation("check", &["--platform", "any+display"]),
        )
        .result
    else {
        panic!("expected the host display");
    };
    assert!(local.display.is_some());
    local.display.take().unwrap().give_back();
    assert!(fake.requests.borrow().is_empty());
}

#[test]
fn remote_only_needs_never_resolve_to_this_host() {
    let fixture = Fixture::new();
    fixture.targets(&serde_json::json!({"host": {"display": true, "gpu": true}}));
    let fake = Fake::exits(0);
    for platform in ["any+display+remote", "any+remote"] {
        let mut setup = Setup::new(&fake);
        setup.display_lock = Some(&FixedDisplayLock(LockState::Unlocked));
        let ran = setup.run(&fixture, &invocation("check", &["--platform", platform]));
        assert!(
            ran.result.is_err(),
            "{platform} resolved to this host: {:?}",
            ran.result
        );
        assert!(fake.requests.borrow().is_empty());
    }
    assert_eq!(fixture.leases(), 0);
}

#[test]
fn a_gpu_need_resolves_to_a_host_that_declares_a_gpu() {
    let fixture = Fixture::new();
    fixture.targets(&serde_json::json!({"host": {"display": true, "gpu": true}}));
    let fake = Fake::exits(0);
    let mut setup = Setup::new(&fake);
    setup.display_lock = Some(&FixedDisplayLock(LockState::Unlocked));
    let Ok(Dispatch::Local(mut local)) = setup
        .run(
            &fixture,
            &invocation("check", &["--platform", "any+display+gpu"]),
        )
        .result
    else {
        panic!("expected the host display for a gpu need");
    };
    assert!(local.display.is_some());
    local.display.take().unwrap().give_back();

    // Without `gpu: true` the host does not meet the need.
    fixture.targets(&serde_json::json!({"host": {"display": true}}));
    let fake = Fake::exits(0);
    let mut setup = Setup::new(&fake);
    setup.display_lock = Some(&FixedDisplayLock(LockState::Unlocked));
    let ran = setup.run(
        &fixture,
        &invocation("check", &["--platform", "any+display+gpu"]),
    );
    assert!(ran.result.is_err(), "{:?}", ran.result);
    assert_eq!(fixture.leases(), 0);
}

#[test]
fn a_host_entry_with_an_unknown_key_still_places_without_display() {
    let fixture = Fixture::new();
    fixture.targets(&serde_json::json!({"host": {"display": true, "future_key": true}}));
    let fake = Fake::exits(0);
    let ran = Setup::new(&fake).run(&fixture, &invocation("check", &["--platform", "any"]));
    assert!(
        matches!(ran.result, Ok(Dispatch::Local(_))),
        "{}",
        ran.stderr
    );
}

#[test]
fn outside_paths_and_invalid_cwd_are_platform_refusals() {
    let fixture = Fixture::new();
    fixture.machine(FOREIGN);
    let outside = fixture.root.join("outside");
    std::fs::create_dir(&outside).unwrap();
    let manifest = fixture.repo.join("Cargo.toml");
    let fake = Fake::exits(0);
    let ran = Setup::new(&fake).in_directory(&outside).run(
        &fixture,
        &invocation(
            "check",
            &[
                "--platform",
                FOREIGN,
                "--manifest-path",
                manifest.to_str().unwrap(),
            ],
        ),
    );
    let error = ran.result.unwrap_err();
    assert!(
        error.starts_with(&format!("refused --platform {FOREIGN}:")),
        "{error}"
    );
    assert!(
        error.contains("working directory is outside the checkout"),
        "{error}"
    );
    assert!(fake.requests.borrow().is_empty());
    assert_eq!(fixture.leases(), 0);

    let fake = Fake::exits(0);
    let ran = Setup::new(&fake).run(
        &fixture,
        &invocation(
            "check",
            &[
                "--platform",
                FOREIGN,
                "--config",
                "env.DATA.value='/Users/someone/private'",
            ],
        ),
    );
    let error = ran.result.unwrap_err();
    assert!(
        error.starts_with(&format!("refused --platform {FOREIGN}:")),
        "{error}"
    );
    assert!(error.contains("local path"), "{error}");
    assert!(fake.requests.borrow().is_empty());
    assert_eq!(fixture.leases(), 0);

    let fake = Fake::exits(0);
    let ran = Setup::new(&fake)
        .in_directory(&fixture.repo.join(".git"))
        .run(&fixture, &invocation("check", &["--platform", FOREIGN]));
    let error = ran.result.unwrap_err();
    assert!(
        error.starts_with(&format!("refused --platform {FOREIGN}:")),
        "{error}"
    );
    assert!(
        error.contains("cwd must not be .git or inside .git"),
        "{error}"
    );
    assert!(fake.requests.borrow().is_empty());
    assert_eq!(fixture.leases(), 0);
}

#[test]
fn unshippable_sources_fall_back_only_when_the_host_matches() {
    let check = |prepare: &dyn Fn(&Fixture), reason: &str| {
        let fixture = Fixture::new();
        prepare(&fixture);
        fixture.machine(FOREIGN);
        let fake = Fake::exits(0);
        let ran = Setup::new(&fake).run(&fixture, &invocation("check", &["--platform", "any"]));
        assert!(
            matches!(ran.result, Ok(Dispatch::Local(_))),
            "{}",
            ran.stderr
        );
        assert!(
            ran.stderr
                .contains(&format!("{reason}; running locally instead")),
            "{}",
            ran.stderr
        );
        assert_eq!(ran.stderr.matches("running locally instead").count(), 1);
        assert!(fake.requests.borrow().is_empty());
        assert_eq!(fixture.leases(), 0);

        let fixture = Fixture::new();
        prepare(&fixture);
        fixture.machine(FOREIGN);
        let fake = Fake::exits(0);
        let ran = Setup::new(&fake).run(&fixture, &invocation("check", &["--platform", FOREIGN]));
        let error = ran.result.unwrap_err();
        assert!(error.contains(reason), "{error}");
        assert!(!ran.stderr.contains("running locally instead"));
        assert!(fake.requests.borrow().is_empty());
        assert_eq!(fixture.leases(), 0);
    };

    check(
        &|fixture| {
            let head = fixture.git(&["rev-parse", "HEAD"]);
            std::fs::create_dir(fixture.repo.join("vendor")).unwrap();
            fixture.git(&[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{head},vendor"),
            ]);
        },
        "submodule vendor is not initialised",
    );
    check(
        &|fixture| {
            fixture.write(".gitattributes", "*.big filter=lfs\n");
            fixture.write("asset.big", "bytes");
        },
        "remote runs do not support Git LFS (asset.big)",
    );
}

#[test]
fn ignored_nested_checkout_settings_fall_back_only_when_the_host_matches() {
    for setting in [".cargo/config.toml", "rust-toolchain.toml"] {
        let prepare = |fixture: &Fixture| {
            fixture.write(
                "member/Cargo.toml",
                "[package]\nname = \"member\"\nversion = \"0.0.0\"\n",
            );
            fixture.write("member/src/lib.rs", "");
            fixture.write(
                ".gitignore",
                format!("ignored.txt\ntarget/\n/member/{setting}\n"),
            );
            fixture.commit();
            let contents = if setting.starts_with(".cargo/") {
                "[build]\njobs = 1\n"
            } else {
                "[toolchain]\nchannel = \"1.100.0\"\n"
            };
            fixture.write(&format!("member/{setting}"), contents);
        };

        let fixture = Fixture::new();
        prepare(&fixture);
        fixture.machine(&host_platform());
        let fake = Fake::exits(0);
        let cwd = fixture.repo.join("member");
        let ran = Setup::new(&fake)
            .in_directory(&cwd)
            .run(&fixture, &invocation("check", &["--platform", "any"]));
        assert!(
            matches!(ran.result, Ok(Dispatch::Local(_))),
            "{}",
            ran.stderr
        );
        assert!(
            ran.stderr.contains(&format!("member/{setting}")),
            "{}",
            ran.stderr
        );
        assert!(
            ran.stderr.contains("running locally instead"),
            "{}",
            ran.stderr
        );
        assert!(fake.requests.borrow().is_empty());
        assert_eq!(fixture.leases(), 0);

        let fixture = Fixture::new();
        prepare(&fixture);
        fixture.machine(FOREIGN);
        let fake = Fake::exits(0);
        let cwd = fixture.repo.join("member");
        let ran = Setup::new(&fake)
            .in_directory(&cwd)
            .run(&fixture, &invocation("check", &["--platform", FOREIGN]));
        let error = ran.result.unwrap_err();
        assert!(error.contains(&format!("member/{setting}")), "{error}");
        assert!(!ran.stderr.contains("running locally instead"));
        assert!(fake.requests.borrow().is_empty());
        assert_eq!(fixture.leases(), 0);
    }
}

#[test]
fn an_admission_deadline_during_source_snapshot_stops_as_admission() {
    use std::os::unix::fs::PermissionsExt;

    struct RestoreBudget;

    impl Drop for RestoreBudget {
        fn drop(&mut self) {
            budget::clear();
        }
    }

    struct RestoreEnvironment {
        path: Option<OsString>,
        real_git: Option<OsString>,
        marker: Option<OsString>,
    }

    impl Drop for RestoreEnvironment {
        fn drop(&mut self) {
            for (name, value) in [
                ("PATH", self.path.take()),
                ("OXIDE_TEST_REAL_GIT", self.real_git.take()),
                ("OXIDE_TEST_GIT_MARKER", self.marker.take()),
            ] {
                if let Some(value) = value {
                    std::env::set_var(name, value);
                } else {
                    std::env::remove_var(name);
                }
            }
        }
    }

    let fixture = Fixture::new();
    fixture.write(".gitmodules", "");
    fixture.commit();
    let path = std::env::var_os("PATH").unwrap();
    let real_git = std::env::split_paths(&path)
        .map(|directory| directory.join("git"))
        .find(|candidate| candidate.is_file())
        .unwrap();
    let shim = fixture.root.join("git-shim");
    std::fs::create_dir(&shim).unwrap();
    let marker = fixture.root.join("git-add-started");
    let script = shim.join("git");
    std::fs::write(
        &script,
        "#!/bin/sh\nif [ \"$3\" = add ] && [ \"$4\" = -A ]; then\n  : > \"$OXIDE_TEST_GIT_MARKER\"\n  /bin/sleep 10\nfi\nexec \"$OXIDE_TEST_REAL_GIT\" \"$@\"\n",
    )
    .unwrap();
    let mut permissions = std::fs::metadata(&script).unwrap().permissions();
    permissions.set_mode(0o700);
    std::fs::set_permissions(&script, permissions).unwrap();
    let _restore = RestoreEnvironment {
        path: Some(path.clone()),
        real_git: std::env::var_os("OXIDE_TEST_REAL_GIT"),
        marker: std::env::var_os("OXIDE_TEST_GIT_MARKER"),
    };
    let mut paths = vec![shim];
    paths.extend(std::env::split_paths(&path));
    std::env::set_var("PATH", std::env::join_paths(paths).unwrap());
    std::env::set_var("OXIDE_TEST_REAL_GIT", real_git);
    std::env::set_var("OXIDE_TEST_GIT_MARKER", &marker);

    let _restore_budget = RestoreBudget;
    budget::clear();
    budget::install(budget::Options {
        admission: Some(Duration::from_secs(5)),
        execution: None,
        events: None,
    })
    .unwrap();
    let fake = Fake::exits(0);
    let ran = Setup::new(&fake).run(&fixture, &invocation("check", &["--platform", "any"]));
    let expired = budget::admission_expired();
    budget::clear();

    assert!(marker.exists(), "the source snapshot did not reach git add");
    assert!(expired, "the admission window did not expire");
    assert!(
        matches!(ran.result, Ok(Dispatch::Exit(124))),
        "{:?}\n{}",
        ran.result,
        ran.stderr
    );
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
        (RunOutcome::Unknown, remote::EXIT_UNCONFIRMED),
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
        (
            RunOutcome::Unknown,
            remote::EXIT_UNCONFIRMED,
            "unknown outcome",
        ),
    ] {
        let fixture = Fixture::new();
        fixture.machine(FOREIGN);
        fixture.write("src/lib.rs", "pub fn one() -> u8 { 3 }\n");
        let record = fixture.root.join("result.json");
        let mut fake = Fake::new(Script::Finish(outcome.clone()));
        fake.source_mode = Some(RunSourceMode::Archive);
        fake.image = Some("ghcr.io/example/rust-runner:1");
        fake.output = vec![
            (Pipe::Stdout, b"to stdout\n"),
            (Pipe::Stderr, b"to stderr\n"),
        ];
        let mut setup = Setup::new(&fake);
        setup.windows.execution = Some(Duration::from_secs(90));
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
        assert_eq!(request.version, RunVersion::V2);
        assert_eq!(request.cwd, None);
        assert_eq!(request.command, ["oxide", "test", "--profile", "quick"]);
        assert_eq!(request.prepare, Some(sent(&["cargo", "fetch"])));
        assert_eq!(request.env["RUSTFLAGS"], "-D warnings");
        assert!(!request.env.contains_key("SECRET"));
        assert!(!request.env.contains_key("RUSTC_WRAPPER"));
        assert!(!request.env.contains_key("CARGO_TARGET_DIR"));
        assert!(!request.env.contains_key("CARGO_PROFILE_DEV_DEBUG"));
        assert_eq!(request.budget, Duration::from_secs(90));
        assert_eq!(request.fallback, Fallback::LocalAllowed);
        assert_eq!(request.owner, RunOwner::Checkout(fixture.repo.clone()));
        assert_eq!(request.source.bundle, None);
        assert!(patch.as_ref().is_some_and(|patch| !patch.is_empty()));
        let tree = &request.source.tree;
        let line = ran
            .stderr
            .lines()
            .find(|line| line.starts_with("oxide: quick · remote "))
            .unwrap();
        assert!(
            line.starts_with(&format!(
                "oxide: quick · remote {FOREIGN} on fake slot 0 · {shown} · ",
            )),
            "{line}"
        );
        assert!(line.ends_with("s · wake 4.1s"), "{line}");
        let written = recorded(&record);
        assert_eq!(written.machine, "fake");
        assert_eq!(written.cwd, None);
        assert_eq!(written.outcome, outcome);
        assert_eq!(written.source_mode, Some(RunSourceMode::Archive));
        assert_eq!(
            written.image.as_deref(),
            Some("ghcr.io/example/rust-runner:1")
        );
        let json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&record).unwrap()).unwrap();
        assert_eq!(json["source_mode"], "archive");
        assert_eq!(json["image"], "ghcr.io/example/rust-runner:1");
        assert_eq!(&written.tree, tree);
        assert_eq!(written.command, request.command);
        assert_eq!(fake.fetched.get(), 0, "a complete stream needs no log");
    }
}

#[test]
fn nested_remote_run_uses_barges_cwd_and_records_the_echo() {
    let fixture = Fixture::new();
    fixture.write(
        "sub/Cargo.toml",
        "[package]\nname='nested'\nversion='0.1.0'\n[workspace]\n",
    );
    fixture.write("sub/src/lib.rs", "");
    fixture.machine(FOREIGN);
    let record = fixture.root.join("nested-result.json");
    let fake = Fake::exits(0);

    let mut setup = Setup::new(&fake).in_directory(&fixture.repo.join("sub"));
    setup
        .environment
        .push((OsString::from("OXIDE_VERBOSE"), OsString::from("1")));
    let ran = setup.run(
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

    assert_eq!(ran.code(), 0, "{}", ran.stderr);
    let requests = fake.requests.borrow();
    let request = &requests[0].0;
    assert_eq!(request.cwd.as_deref(), Some("sub"));
    let prepare = request.prepare.as_ref().unwrap();
    assert_eq!(prepare[0..2], ["sh", "-c"]);
    assert!(prepare[2].contains("exec \"$@\""));
    assert!(!prepare[2].contains("cd --"));
    assert_eq!(request.command, ["oxide", "check", "--profile", "quick"]);
    assert_eq!(recorded(&record).cwd.as_deref(), Some("sub"));
    assert!(
        ran.stderr
            .lines()
            .any(|line| line.starts_with("oxide: detail:") && line.contains("cwd sub")),
        "{}",
        ran.stderr
    );
}

#[test]
fn nextest_run_keeps_its_strategy_label() {
    let fixture = Fixture::new();
    fixture.machine(FOREIGN);
    let fake = Fake::exits(0);
    let mut setup = Setup::new(&fake);
    setup
        .environment
        .push((OsString::from("OXIDE_VERBOSE"), OsString::from("1")));
    let ran = setup.run(
        &fixture,
        &invocation("nextest", &["run", "--platform", FOREIGN]),
    );
    assert_eq!(ran.code(), 0);
    assert!(
        ran.stderr.contains("strategy build+execute"),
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
fn exec_cargo_verification_uses_the_remote_command_builder() {
    let fixture = Fixture::new();
    fixture.machine(FOREIGN);
    let rustup_home = fixture.root.join("rustup");
    let cargo = rustup_home.join("toolchains/1.97.1-aarch64-apple-darwin/bin/cargo");
    std::fs::create_dir_all(cargo.parent().unwrap()).unwrap();
    std::fs::write(&cargo, "fixture Cargo").unwrap();
    fixture.write("specs/machine.json", "{}");
    fixture.write(
        "member/Cargo.toml",
        "[package]\nname = \"member\"\nversion = \"0.0.0\"\n",
    );
    fixture.write("member/src/lib.rs", "");
    let target_spec = fixture.repo.join("specs/machine.json");
    let member_manifest = fixture.repo.join("member/Cargo.toml");
    for (prefix, tool, expected, fetch) in [
        (
            &[][..],
            &[
                "cargo",
                "nextest",
                "run",
                "-p",
                "x",
                "--lib",
                "-E",
                "test(/foo::bar/)",
            ][..],
            vec![
                "oxide",
                "exec",
                "--profile",
                "quick",
                "--",
                "cargo",
                "nextest",
                "run",
                "-p",
                "x",
                "--lib",
                "-E",
                "test(/foo::bar/)",
            ],
            vec!["cargo", "fetch"],
        ),
        (
            &["--admission-budget", "15s", "--execution-budget", "60s"],
            &["cargo", "test", "--workspace", "--", "--test-threads=1"],
            vec![
                "oxide",
                "exec",
                "--profile",
                "quick",
                "--",
                "cargo",
                "test",
                "--workspace",
                "--",
                "--test-threads=1",
            ],
            vec!["cargo", "fetch"],
        ),
        (
            &[],
            &["cargo", "+1.97.1", "check", "--offline"],
            vec![
                "oxide",
                "exec",
                "--profile",
                "quick",
                "--",
                "cargo",
                "+1.97.1",
                "check",
                "--offline",
            ],
            vec!["cargo", "+1.97.1", "fetch"],
        ),
        (
            &[
                "--profile",
                "debug",
                "--manifest-path",
                member_manifest.to_str().unwrap(),
            ],
            &[
                cargo.to_str().unwrap(),
                "clippy",
                "--target",
                target_spec.to_str().unwrap(),
                "--config=net.offline=true",
            ],
            vec![
                "oxide",
                "exec",
                "--profile",
                "debug",
                "--manifest-path",
                "member/Cargo.toml",
                "--",
                "cargo",
                "+1.97.1",
                "clippy",
                "--target",
                "specs/machine.json",
                "--config=net.offline=true",
            ],
            vec!["cargo", "+1.97.1", "fetch"],
        ),
    ] {
        let mut options = args(&["--platform", FOREIGN]);
        options.extend(args(prefix));
        options.push(OsString::from("--"));
        options.extend(args(tool));
        let invocation = parse_exec(&options).unwrap().unwrap();
        let fake = Fake::exits(0);
        let mut setup = Setup::new(&fake);
        setup.environment = environment(&[
            ("RUSTUP_HOME", rustup_home.to_str().unwrap()),
            ("RUSTFLAGS", "-D warnings"),
            ("CARGO_TARGET_DIR", "/wrapper/target"),
            ("CARGO_PROFILE_DEV_DEBUG", "full"),
        ]);
        let ran = setup.run(&fixture, &invocation);
        assert_eq!(ran.code(), 0, "{tool:?}: {}", ran.stderr);
        let requests = fake.requests.borrow();
        assert_eq!(requests.len(), 1, "{tool:?}");
        let request = &requests[0].0;
        assert_eq!(request.command, expected, "{tool:?}");
        assert_eq!(request.prepare, Some(sent(&fetch)), "{tool:?}");
        assert_eq!(request.env["RUSTFLAGS"], "-D warnings");
        assert!(!request.env.contains_key("CARGO_TARGET_DIR"));
        assert!(!request.env.contains_key("RUSTUP_HOME"));
        assert!(!request.env.contains_key("RUSTC_WRAPPER"));
        assert!(!request.env.contains_key("CARGO_PROFILE_DEV_DEBUG"));
        assert_eq!(fixture.leases(), 0);
    }
    // `exec`'s own `--manifest-path` outside the checkout is also refused.
    let outside = fixture.root.join("outside/Cargo.toml");
    let invocation = parse_exec(&args(&[
        "--platform",
        FOREIGN,
        "--manifest-path",
        outside.to_str().unwrap(),
        "--",
        "cargo",
        "check",
    ]))
    .unwrap()
    .unwrap();
    let error = Setup::new(&Fake::exits(0))
        .run(&fixture, &invocation)
        .result
        .unwrap_err();
    assert!(error.contains("outside the checkout"), "{error}");
}

#[test]
fn exec_cargo_refuses_options_that_cannot_travel() {
    let fixture = Fixture::new();
    fixture.machine(FOREIGN);
    let fake = Fake::exits(0);
    let outside = fixture.root.join("nextest.toml");
    for (options, refusal) in [
        (
            &["nextest", "run", "--config-file", outside.to_str().unwrap()][..],
            "--config-file names a local path outside the checkout",
        ),
        (
            &["check", "--config", "build.target-dir='wrapper'"],
            "owns build and target",
        ),
        (&["clippy", "--fix"], "clippy --fix"),
    ] {
        let mut given = args(&["--platform", FOREIGN, "--", "cargo"]);
        given.extend(args(options));
        let invocation = parse_exec(&given).unwrap().unwrap();
        let ran = Setup::new(&fake).run(&fixture, &invocation);
        let error = ran.result.unwrap_err();
        assert!(error.contains(refusal), "{options:?}: {error}");
        assert!(fake.requests.borrow().is_empty());
        assert_eq!(fixture.leases(), 0);
    }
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
    let Ok(Dispatch::Local(LocalDispatch {
        record: Some(local),
        reserved: None,
        ..
    })) = ran.result
    else {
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
fn a_fetching_failure_falls_back_to_a_matching_host() {
    let fixture = Fixture::new();
    let platform = host_platform();
    fixture.machine(&platform);
    let record = fixture.root.join("result.json");
    let fake = Fake::new(Script::Finish(RunOutcome::Infrastructure {
        stage: RunStage::Fetching,
        reason: "private dependency fetch failed".to_owned(),
    }));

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

    assert!(ran
        .stderr
        .contains("failed at Fetching: private dependency fetch failed; running locally instead"));
    assert_eq!(fake.requests.borrow().len(), 1);
    assert!(!record.exists(), "the remote failure is not the run record");
    let Ok(Dispatch::Local(LocalDispatch {
        record: Some(local),
        reserved: None,
        ..
    })) = ran.result
    else {
        panic!("expected a recorded local fallback: {:?}", ran.result);
    };
    local
        .finish(RunOutcome::Exited { code: 0 }, Some(Instant::now()))
        .unwrap();
    let written = recorded(&record);
    assert_eq!(written.machine, "local");
    assert_eq!(written.image, None);
}

#[test]
fn a_prepare_failure_falls_back_to_a_matching_host_and_never_reports_its_status_as_the_commands() {
    let fixture = Fixture::new();
    let platform = host_platform();
    fixture.machine(&platform);
    let record = fixture.root.join("result.json");
    let mut fake = Fake::exits(101);
    fake.failed_stage = Some(RunStage::Preparing);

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
        ran.stderr
            .contains("failed at Preparing: exited 101; running locally instead"),
        "{}",
        ran.stderr
    );
    assert_eq!(fake.requests.borrow().len(), 1);
    assert!(!record.exists(), "the remote failure is not the run record");
    let Ok(Dispatch::Local(LocalDispatch {
        record: Some(local),
        reserved: None,
        ..
    })) = ran.result
    else {
        panic!("expected a recorded local fallback: {:?}", ran.result);
    };
    local
        .finish(RunOutcome::Exited { code: 0 }, Some(Instant::now()))
        .unwrap();
    assert_eq!(recorded(&record).machine, "local");

    // Off a matching host the failure stands: the command never ran, so the
    // prepare's status 101 is not reported as its own.
    fixture.machine(FOREIGN);
    let mut fake = Fake::exits(101);
    fake.failed_stage = Some(RunStage::Preparing);
    let mut setup = Setup::new(&fake);
    setup
        .environment
        .push((OsString::from("OXIDE_VERBOSE"), OsString::from("1")));
    let ran = setup.run(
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
    assert_eq!(ran.code(), 75, "{}", ran.stderr);
    assert!(
        ran.stderr.contains("failed at Preparing: exited 101\n"),
        "{}",
        ran.stderr
    );
    assert!(
        ran.stderr.contains("toolchain 1.100.0") && ran.stderr.contains("· failed at Preparing ·"),
        "{}",
        ran.stderr
    );
    let written = recorded(&record);
    assert_eq!(written.failed_stage, Some(RunStage::Preparing));
    assert_eq!(written.outcome, RunOutcome::Exited { code: 101 });
    assert_eq!(fixture.leases(), 0);
}

#[test]
fn prepare_launcher_exports_barges_places_and_command_runs_oxide_directly() {
    const EXPORTS: &str = "export CARGO_TARGET_DIR=\"$BARGE_CACHE_DIR/target\" CARGO_HOME=\"$BARGE_SHARED_CACHE_DIR/cargo\" CARGO_NET_GIT_FETCH_WITH_CLI=true";
    assert_eq!(
        sent(&["cargo", "fetch"]),
        [
            "sh",
            "-c",
            &format!("{EXPORTS}; exec \"$@\""),
            "sh",
            "cargo",
            "fetch"
        ]
    );
    let fixture = Fixture::new();
    let built = build_in(&fixture, "", &invocation("check", &[]), &[]).unwrap();
    assert_eq!(built.argv, ["oxide", "check", "--profile", "quick"]);
}

#[test]
fn prepare_locks_exactly_when_the_uploaded_tree_holds_a_lock() {
    let fixture = Fixture::new();
    fixture.machine(FOREIGN);
    let prepared = |fixture: &Fixture| {
        let fake = Fake::exits(0);
        let ran = Setup::new(&fake).run(fixture, &invocation("check", &["--platform", FOREIGN]));
        assert_eq!(ran.code(), 0, "{}", ran.stderr);
        let requests = fake.requests.borrow();
        requests[0].0.prepare.clone().unwrap()
    };
    assert_eq!(prepared(&fixture), sent(&["cargo", "fetch"]));

    // An untracked lock is uploaded with the tree, so the machine locks to it.
    fixture.write("Cargo.lock", "version = 4\n");
    assert_eq!(prepared(&fixture), sent(&["cargo", "fetch", "--locked"]));

    // A lock the checkout ignores is not uploaded, so the machine has none.
    fixture.write(".gitignore", "ignored.txt\ntarget/\nCargo.lock\n");
    assert_eq!(prepared(&fixture), sent(&["cargo", "fetch"]));
}

#[test]
fn prepare_fetches_the_manifest_the_command_names() {
    let fixture = Fixture::new();
    fixture.write(
        "member/Cargo.toml",
        "[package]\nname = \"member\"\nversion = \"0.0.0\"\n",
    );
    fixture.write("member/src/lib.rs", "pub fn two() -> u8 { 2 }\n");

    let below = build_in(&fixture, "member", &invocation("check", &[]), &[]).unwrap();
    assert_eq!(below.prepare, ["cargo", "fetch"]);
    assert_eq!(below.argv, ["oxide", "check", "--profile", "quick"]);

    let given = build_in(
        &fixture,
        "",
        &invocation("check", &["--manifest-path", "member/Cargo.toml"]),
        &[],
    )
    .unwrap();
    assert_eq!(
        given.prepare,
        ["cargo", "fetch", "--manifest-path", "member/Cargo.toml"]
    );
}

#[test]
fn prepare_carries_the_commands_config_but_never_net_offline() {
    let fixture = Fixture::new();
    let patch = "patch.crates-io.dep.git=\"https://example.test/dep.git\"";
    let built = build_in(
        &fixture,
        "",
        &invocation("check", &["--config", patch, "--config=net.offline=true"]),
        &[],
    )
    .unwrap();
    // A patch changes what is fetched, so prepare sees it; the offline setting
    // is the command's alone, since prepare has network access by design.
    assert_eq!(built.prepare, ["cargo", "fetch", "--config", patch]);
    assert!(built.argv.iter().any(|word| word.contains("net.offline")));
}

#[test]
fn prepare_locks_to_the_lock_cargo_uses_for_the_selected_manifest() {
    // An independent nested workspace: the root lock is unrelated to it.
    let fixture = Fixture::new();
    fixture.write("Cargo.lock", "version = 4\n");
    fixture.write(
        "nested/Cargo.toml",
        "[workspace]\nmembers = []\n\n[package]\nname = \"nested\"\nversion = \"0.0.0\"\n",
    );
    fixture.write("nested/src/lib.rs", "");
    let selected = |fixture: &Fixture| {
        build_in(
            fixture,
            "",
            &invocation("check", &["--manifest-path", "nested/Cargo.toml"]),
            &[],
        )
        .unwrap()
        .prepare
    };
    assert_eq!(
        selected(&fixture),
        ["cargo", "fetch", "--manifest-path", "nested/Cargo.toml"]
    );

    // Its own lock is the one Cargo reads, so the fetch locks to it.
    fixture.write("nested/Cargo.lock", "version = 4\n");
    assert_eq!(
        selected(&fixture),
        [
            "cargo",
            "fetch",
            "--locked",
            "--manifest-path",
            "nested/Cargo.toml"
        ]
    );
}

#[test]
fn a_workspace_member_locks_to_the_workspace_root_lock() {
    let fixture = Fixture::new();
    fixture.write(
        "Cargo.toml",
        "[workspace]\nmembers = [\"member\"]\n\n[package]\nname = \"app\"\nversion = \"0.0.0\"\n",
    );
    fixture.write("Cargo.lock", "version = 4\n");
    fixture.write(
        "member/Cargo.toml",
        "[package]\nname = \"member\"\nversion = \"0.0.0\"\n",
    );
    fixture.write("member/src/lib.rs", "");
    let built = build_in(&fixture, "member", &invocation("check", &[]), &[]).unwrap();
    assert_eq!(built.prepare, ["cargo", "fetch", "--locked"]);
}

#[test]
fn an_excluded_package_locks_to_its_own_lock_not_the_root_workspace_lock() {
    // The root workspace excludes `nested`, so Cargo selects `nested` as its own
    // workspace and reads `nested/Cargo.lock`. The root lock is unrelated.
    let fixture = Fixture::new();
    fixture.write(
        "Cargo.toml",
        "[workspace]\nmembers = []\nexclude = [\"nested\"]\n\n[package]\nname = \"app\"\nversion = \"0.0.0\"\n",
    );
    fixture.write("Cargo.lock", "version = 4\n");
    fixture.write(
        "nested/Cargo.toml",
        "[package]\nname = \"nested\"\nversion = \"0.0.0\"\n",
    );
    fixture.write("nested/src/lib.rs", "");
    let selected = |fixture: &Fixture| {
        build_in(
            fixture,
            "",
            &invocation("check", &["--manifest-path", "nested/Cargo.toml"]),
            &[],
        )
        .unwrap()
        .prepare
    };
    assert_eq!(
        selected(&fixture),
        ["cargo", "fetch", "--manifest-path", "nested/Cargo.toml"]
    );
    fixture.write("nested/Cargo.lock", "version = 4\n");
    assert_eq!(
        selected(&fixture),
        [
            "cargo",
            "fetch",
            "--locked",
            "--manifest-path",
            "nested/Cargo.toml"
        ]
    );
}

#[test]
fn an_explicit_package_workspace_locks_to_the_named_workspace_lock() {
    let fixture = Fixture::new();
    fixture.write(
        "Cargo.toml",
        "[workspace]\nmembers = [\"nested\"]\n\n[package]\nname = \"app\"\nversion = \"0.0.0\"\n",
    );
    fixture.write("Cargo.lock", "version = 4\n");
    fixture.write(
        "nested/Cargo.toml",
        "[package]\nname = \"nested\"\nversion = \"0.0.0\"\nworkspace = \"..\"\n",
    );
    fixture.write("nested/src/lib.rs", "");
    let built = build_in(&fixture, "nested", &invocation("check", &[]), &[]).unwrap();
    assert_eq!(built.prepare, ["cargo", "fetch", "--locked"]);
}

#[test]
fn a_package_cargo_cannot_place_is_refused_before_the_run() {
    // Not a member and not excluded: Cargo refuses it, so the command would too.
    let fixture = Fixture::new();
    fixture.write(
        "Cargo.toml",
        "[workspace]\nmembers = []\n\n[package]\nname = \"app\"\nversion = \"0.0.0\"\n",
    );
    fixture.write(
        "nested/Cargo.toml",
        "[package]\nname = \"nested\"\nversion = \"0.0.0\"\n",
    );
    fixture.write("nested/src/lib.rs", "");
    let error = build_in(&fixture, "nested", &invocation("check", &[]), &[]).unwrap_err();
    assert!(error.contains("cannot place nested/Cargo.toml"), "{error}");
}

#[test]
fn a_toolchain_the_local_machine_lacks_still_selects_the_lock() {
    // The lock is chosen from the upload with no local Cargo, so a pinned
    // toolchain that is not installed here does not stop the run.
    let fixture = Fixture::new();
    fixture.machine(FOREIGN);
    fixture.write(
        "nested/Cargo.toml",
        "[package]\nname = \"nested\"\nversion = \"0.0.0\"\nedition = \"2024\"\n",
    );
    fixture.write("nested/src/lib.rs", "");
    fixture.write("nested/Cargo.lock", "version = 4\n");
    let mut options = args(&["--platform", FOREIGN, "--"]);
    options.extend(args(&[
        "cargo",
        "+1.999.0",
        "check",
        "--manifest-path",
        "nested/Cargo.toml",
    ]));
    let invocation = parse_exec(&options).unwrap().unwrap();
    let fake = Fake::exits(0);
    let setup = Setup::new(&fake);
    let ran = setup.run(&fixture, &invocation);
    assert_eq!(ran.code(), 0, "{}", ran.stderr);
    let requests = fake.requests.borrow();
    assert_eq!(
        requests[0].0.prepare,
        Some(sent(&[
            "cargo",
            "+1.999.0",
            "fetch",
            "--locked",
            "--manifest-path",
            "nested/Cargo.toml"
        ]))
    );
}

#[test]
fn an_ignored_root_manifest_is_not_a_workspace_the_machine_sees() {
    // The root manifest is ignored, so the upload lacks it. Its empty
    // `[workspace]` would refuse `nested` if the checkout were consulted; the
    // machine sees `nested` as its own package and reads its own lock.
    let fixture = Fixture::new();
    fixture.git(&["rm", "--cached", "--quiet", "Cargo.toml"]);
    fixture.write(".gitignore", "ignored.txt\ntarget/\n/Cargo.toml\n");
    fixture.write(
        "Cargo.toml",
        "[workspace]\nmembers = []\n\n[package]\nname = \"app\"\nversion = \"0.0.0\"\n",
    );
    fixture.write(
        "nested/Cargo.toml",
        "[package]\nname = \"nested\"\nversion = \"0.0.0\"\n",
    );
    fixture.write("nested/src/lib.rs", "");
    fixture.commit();
    let selected = |fixture: &Fixture| {
        build_in(
            fixture,
            "",
            &invocation("check", &["--manifest-path", "nested/Cargo.toml"]),
            &[],
        )
        .unwrap()
        .prepare
    };
    assert_eq!(
        selected(&fixture),
        ["cargo", "fetch", "--manifest-path", "nested/Cargo.toml"]
    );
    fixture.write("nested/Cargo.lock", "version = 4\n");
    assert_eq!(
        selected(&fixture),
        [
            "cargo",
            "fetch",
            "--locked",
            "--manifest-path",
            "nested/Cargo.toml"
        ]
    );
}

#[test]
fn a_run_below_an_ignored_manifest_names_the_manifest_the_upload_holds() {
    // `nested/Cargo.toml` is ignored, so the machine has only the root manifest.
    // Naming the ignored file would point the machine at nothing.
    let fixture = Fixture::new();
    fixture.write(".gitignore", "ignored.txt\ntarget/\nnested/Cargo.toml\n");
    fixture.write(
        "nested/Cargo.toml",
        "[package]\nname = \"nested\"\nversion = \"0.0.0\"\n",
    );
    fixture.write("nested/src/lib.rs", "");
    let built = build_in(&fixture, "nested/src", &invocation("check", &[]), &[]).unwrap();
    assert_eq!(built.prepare, ["cargo", "fetch"]);
}

#[test]
fn a_path_dependency_under_the_workspace_is_a_member_and_locks_to_its_lock() {
    // Cargo adds `dep` to the workspace because `app` depends on it by path and
    // it sits under the root, though `members` names only `app`.
    let fixture = Fixture::new();
    fixture.write(
        "Cargo.toml",
        "[workspace]\nmembers = [\"app\"]\n\n[package]\nname = \"app\"\nversion = \"0.0.0\"\n",
    );
    fixture.write("Cargo.lock", "version = 4\n");
    fixture.write(
        "app/Cargo.toml",
        "[package]\nname = \"app\"\nversion = \"0.0.0\"\n\n[dependencies]\ndep = { path = \"../dep\" }\n",
    );
    fixture.write("app/src/lib.rs", "");
    fixture.write(
        "dep/Cargo.toml",
        "[package]\nname = \"dep\"\nversion = \"0.0.0\"\n",
    );
    fixture.write("dep/src/lib.rs", "");
    let built = build_in(
        &fixture,
        "",
        &invocation("check", &["--manifest-path", "dep/Cargo.toml"]),
        &[],
    )
    .unwrap();
    assert_eq!(
        built.prepare,
        [
            "cargo",
            "fetch",
            "--locked",
            "--manifest-path",
            "dep/Cargo.toml"
        ]
    );
}

#[test]
fn a_path_dependency_the_workspace_excludes_is_its_own_workspace() {
    let fixture = Fixture::new();
    fixture.write(
        "Cargo.toml",
        "[workspace]\nmembers = [\"app\"]\nexclude = [\"dep\"]\n\n[package]\nname = \"app\"\nversion = \"0.0.0\"\n",
    );
    fixture.write("Cargo.lock", "version = 4\n");
    fixture.write(
        "app/Cargo.toml",
        "[package]\nname = \"app\"\nversion = \"0.0.0\"\n\n[dependencies]\ndep = { path = \"../dep\" }\n",
    );
    fixture.write("app/src/lib.rs", "");
    fixture.write(
        "dep/Cargo.toml",
        "[package]\nname = \"dep\"\nversion = \"0.0.0\"\n",
    );
    fixture.write("dep/src/lib.rs", "");
    let built = build_in(
        &fixture,
        "",
        &invocation("check", &["--manifest-path", "dep/Cargo.toml"]),
        &[],
    )
    .unwrap();
    assert_eq!(
        built.prepare,
        ["cargo", "fetch", "--manifest-path", "dep/Cargo.toml"]
    );
}

#[test]
fn path_dependencies_count_in_every_section_and_transitively() {
    // `app` reaches `dev` in dev-dependencies, `dev` reaches `leaf` in a target
    // table, and `leaf` reaches `shared` through `[workspace.dependencies]`.
    let fixture = Fixture::new();
    fixture.write(
        "Cargo.toml",
        "[workspace]\nmembers = [\"app\"]\n\n[workspace.dependencies]\nshared = { path = \"shared\" }\n\n[package]\nname = \"app\"\nversion = \"0.0.0\"\n",
    );
    fixture.write("Cargo.lock", "version = 4\n");
    fixture.write(
        "app/Cargo.toml",
        "[package]\nname = \"app\"\nversion = \"0.0.0\"\n\n[dev-dependencies]\ndev = { path = \"../dev\" }\n",
    );
    fixture.write("app/src/lib.rs", "");
    fixture.write(
        "dev/Cargo.toml",
        "[package]\nname = \"dev\"\nversion = \"0.0.0\"\n\n[target.'cfg(unix)'.dependencies]\nleaf = { path = \"../leaf\" }\n",
    );
    fixture.write("dev/src/lib.rs", "");
    fixture.write(
        "leaf/Cargo.toml",
        "[package]\nname = \"leaf\"\nversion = \"0.0.0\"\n\n[dependencies]\nshared = { workspace = true }\n",
    );
    fixture.write("leaf/src/lib.rs", "");
    fixture.write(
        "shared/Cargo.toml",
        "[package]\nname = \"shared\"\nversion = \"0.0.0\"\n",
    );
    fixture.write("shared/src/lib.rs", "");
    for leaf in ["dev", "leaf", "shared"] {
        let manifest = format!("{leaf}/Cargo.toml");
        let built = build_in(
            &fixture,
            "",
            &invocation("check", &["--manifest-path", &manifest]),
            &[],
        )
        .unwrap();
        assert_eq!(
            built.prepare,
            [
                "cargo",
                "fetch",
                "--locked",
                "--manifest-path",
                manifest.as_str()
            ],
            "{leaf}"
        );
    }
}

#[test]
fn a_path_dependency_reached_only_through_a_package_outside_the_workspace_is_refused() {
    // Cargo does not follow `outside` (it is outside `ws`), so `ws/inner` is not
    // a member through it and Cargo refuses it.
    let fixture = Fixture::new();
    fixture.write("ws/Cargo.toml", "[workspace]\nmembers = [\"app\"]\n");
    fixture.write(
        "ws/app/Cargo.toml",
        "[package]\nname = \"app\"\nversion = \"0.0.0\"\n\n[dependencies]\noutside = { path = \"../../outside\" }\n",
    );
    fixture.write("ws/app/src/lib.rs", "");
    fixture.write(
        "ws/inner/Cargo.toml",
        "[package]\nname = \"inner\"\nversion = \"0.0.0\"\n",
    );
    fixture.write("ws/inner/src/lib.rs", "");
    fixture.write(
        "outside/Cargo.toml",
        "[package]\nname = \"outside\"\nversion = \"0.0.0\"\n\n[dependencies]\ninner = { path = \"../ws/inner\" }\n",
    );
    fixture.write("outside/src/lib.rs", "");
    let error = build_in(
        &fixture,
        "",
        &invocation("check", &["--manifest-path", "ws/inner/Cargo.toml"]),
        &[],
    )
    .unwrap_err();
    assert!(
        error.contains("cannot place ws/inner/Cargo.toml"),
        "{error}"
    );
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
    assert!(ran.stderr.contains("connection loss"), "{}", ran.stderr);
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

    // A signal after the machine has reported the command running cancels it;
    // the fake machine's own report is the trigger, never a poll count.
    let fake = Fake::new(Script::UntilCancelled { started: true });
    let reported = &fake.reported_start;
    let interrupted = || reported.load(Ordering::SeqCst).then_some(libc::SIGINT);
    let mut setup = Setup::new(&fake);
    setup.interrupted = &interrupted;
    let ran = setup.run(&fixture, &check);
    assert_eq!(ran.code(), 130, "{}", ran.stderr);
    assert_eq!(fake.requests.borrow().len(), 1);
    assert_eq!(fixture.leases(), 0);

    // Still preparing when the window closes: the admission deadline. The
    // window is an hour away in real time and closes once the machine holds
    // the request, so a slow host cannot spend the window before the machine
    // is reached and a fast one does not wait for it.
    let start = Instant::now();
    let deadline = start + Duration::from_secs(3600);
    let fake = Fake::new(Script::UntilCancelled { started: false });
    let called = &fake.called;
    let clock = || {
        if called.load(Ordering::SeqCst) {
            deadline
        } else {
            start
        }
    };
    let mut setup = Setup::new(&fake);
    setup.windows.admission = Some(deadline);
    setup.clock = &clock;
    let ran = setup.run(&fixture, &check);
    assert_eq!(ran.code(), 124, "{}", ran.stderr);
    assert_eq!(fake.requests.borrow().len(), 1);
    assert_eq!(fixture.leases(), 0);
}

/// A nested command's outer deadline is absolute: the time spent preparing
/// and waiting for a machine comes out of what the machine gets.
#[test]
fn a_delayed_nested_run_gets_only_what_is_left_of_the_outer_deadline() {
    let fixture = Fixture::new();
    fixture.machine(FOREIGN);
    let check = invocation("check", &["--platform", FOREIGN]);
    for (own, longest) in [(None, 28_500), (Some(90), 28_500), (Some(2), 2_000)] {
        budget::clear();
        if let Some(own) = own {
            budget::install(budget::Options {
                execution: Some(Duration::from_secs(own)),
                ..budget::Options::default()
            })
            .unwrap();
        }
        let deadline = Instant::now() + Duration::from_secs(30);
        budget::cap_to_outer(deadline).unwrap();
        let windows = Windows::current();
        assert_eq!(windows.inherited, Some(deadline));
        assert_eq!(windows.admission, Some(deadline));
        assert_eq!(windows.execution, own.map(Duration::from_secs));
        let held = fixture.occupy();
        let barge = fixture.barge.clone();
        let id = held.id().to_owned();
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(1500));
            barge.machine_return(&id).unwrap();
        });
        let fake = Fake::exits(0);
        let mut setup = Setup::new(&fake);
        setup.windows = windows;
        let ran = setup.run(&fixture, &check);
        release.join().unwrap();
        assert_eq!(ran.code(), 0, "{}", ran.stderr);
        let sent = fake.requests.borrow()[0].0.budget;
        assert!(
            !sent.is_zero() && sent <= Duration::from_millis(longest),
            "{own:?}: {sent:?}"
        );
        budget::clear();
    }
}

#[test]
fn the_outer_deadline_cancels_the_machine() {
    // Before the command starts it is the admission deadline; once it is
    // running, the execution budget. The window is a whole hour away in real
    // time and the clock jumps past it at a point the machine itself reports,
    // so neither assertion depends on how long the host spends before the
    // machine is reached.
    for (started, code) in [(false, 124), (true, 125)] {
        let fixture = Fixture::new();
        fixture.machine(FOREIGN);
        let record = fixture.root.join("result.json");
        budget::clear();
        let start = Instant::now();
        let deadline = start + Duration::from_secs(3600);
        budget::cap_to_outer(deadline).unwrap();
        let fake = Fake::new(Script::UntilCancelled { started });
        // The window closes once the machine holds the request, or once it has
        // reported the command running; which one is the case under test.
        let reached = if started {
            &fake.reported_start
        } else {
            &fake.called
        };
        let clock = || {
            if reached.load(Ordering::SeqCst) {
                deadline
            } else {
                start
            }
        };
        let mut setup = Setup::new(&fake);
        setup.windows = Windows::current();
        setup.clock = &clock;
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
        assert_eq!(ran.code(), code, "{}: {}", started, ran.stderr);
        assert_eq!(fake.requests.borrow().len(), 1);
        assert_eq!(
            recorded(&record).outcome,
            if started {
                RunOutcome::BudgetExpired
            } else {
                RunOutcome::Cancelled
            }
        );
        assert_eq!(fixture.leases(), 0);
        budget::clear();
    }
    // A deadline already passed starts nothing on the machine.
    let fixture = Fixture::new();
    fixture.machine(FOREIGN);
    let fake = Fake::exits(0);
    let mut setup = Setup::new(&fake);
    setup.windows.inherited = Some(Instant::now());
    let ran = setup.run(&fixture, &invocation("check", &["--platform", FOREIGN]));
    assert_eq!(ran.code(), 124, "{}", ran.stderr);
    assert!(fake.requests.borrow().is_empty());
    assert_eq!(fixture.leases(), 0);
}

#[test]
fn an_ended_outer_session_cancels_the_machine() {
    let fixture = Fixture::new();
    let platform = host_platform();
    fixture.machine(&platform);
    let check = invocation("check", &["--platform", &platform]);
    for script in [
        Script::UntilCancelled { started: true },
        Script::UntilCancelled { started: false },
    ] {
        let polls = AtomicUsize::new(0);
        let ended = || polls.fetch_add(1, Ordering::SeqCst) >= 6;
        let fake = Fake::new(script);
        let mut setup = Setup::new(&fake);
        setup.outer_ended = &ended;
        let ran = setup.run(&fixture, &check);
        let error = ran.result.unwrap_err();
        assert!(error.contains("outer Oxide session ended"), "{error}");
        assert_eq!(fake.requests.borrow().len(), 1);
        assert_eq!(fixture.leases(), 0);
    }
    // A machine failure after the session ended starts nothing here.
    let polls = AtomicUsize::new(0);
    let ended = || polls.fetch_add(1, Ordering::SeqCst) >= 3;
    let fake = Fake::fails();
    let mut setup = Setup::new(&fake);
    setup.outer_ended = &ended;
    let ran = setup.run(&fixture, &check);
    assert!(
        !matches!(ran.result, Ok(Dispatch::Local(..))),
        "{:?}",
        ran.result
    );
    assert_eq!(fixture.leases(), 0);
}

#[test]
#[allow(unsafe_code, reason = "Sends a signal to the test child")]
fn real_signals_return_remote_leases() {
    const MARKER: &str = "OXIDE_TEST_REMOTE_SIGNAL_MARKER";
    const PHASE: &str = "OXIDE_TEST_REMOTE_SIGNAL_PHASE";
    if let Some(marker) = std::env::var_os(MARKER) {
        crate::process::install_signal_handlers().unwrap();
        let fixture = Fixture::new();
        fixture.machine(FOREIGN);
        let phase = std::env::var(PHASE).unwrap();
        let occupied = (phase == "placement").then(|| fixture.occupy());
        let mut fake = if phase == "running" {
            Fake::new(Script::UntilCancelled { started: true })
        } else {
            Fake::exits(0)
        };
        fake.signal_marker = Some(marker.into());
        if phase == "fetching" {
            use barge::run::OutputStatus::Collected;
            fixture.write("src/main.rs", "fn main() {}\n");
            fake.artifacts = vec![(Collected, b"binary"), (Collected, b"1")];
        }
        let polls = AtomicUsize::new(0);
        let interrupted = || {
            if phase == "placement" && polls.fetch_add(1, Ordering::SeqCst) == 1 {
                std::fs::write(fake.signal_marker.as_ref().unwrap(), "placement").unwrap();
            }
            crate::process::received_signal()
        };
        let mut setup = Setup::new(&fake);
        setup.interrupted = &interrupted;
        let command = if phase == "fetching" {
            invocation("build", &["--platform", FOREIGN, "--bin", "app"])
        } else {
            invocation("check", &["--platform", FOREIGN])
        };
        let ran = setup.run(&fixture, &command);
        assert_ne!(ran.code(), 0, "{}", ran.stderr);
        assert_eq!(fixture.leases(), usize::from(occupied.is_some()));
        if let Some(lease) = occupied {
            fixture.barge.machine_return(lease.id()).unwrap();
        }
        return;
    }
    let root =
        crate::test_fixture::temp_dir().join(format!("remote-signals-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    for phase in ["placement", "running", "fetching"] {
        for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            let marker = root.join(format!("{phase}-{signal}"));
            let mut child = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "platform::tests::real_signals_return_remote_leases",
                    "--nocapture",
                ])
                .env(MARKER, &marker)
                .env(PHASE, phase)
                .spawn()
                .unwrap();
            let limit = Instant::now() + Duration::from_secs(30);
            while !marker.exists() {
                assert!(
                    Instant::now() < limit,
                    "{phase}: child did not reach its marker"
                );
                assert!(
                    child.try_wait().unwrap().is_none(),
                    "{phase}: child exited early"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
            // SAFETY: the child is alive and its PID belongs to this test.
            assert_eq!(
                unsafe { libc::kill(child.id().try_into().unwrap(), signal) },
                0
            );
            assert!(child.wait().unwrap().success(), "{phase}: signal {signal}");
        }
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_panic_after_placement_returns_the_lease() {
    let fixture = Fixture::new();
    fixture.machine(FOREIGN);
    let lease = fixture.occupy();
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _placement = GuardedResolution::new(
            &fixture.barge,
            Resolution::Remote {
                lease,
                why: String::new(),
                candidates: Vec::new(),
            },
        );
        panic!("placement reporting panicked");
    }));
    assert!(panicked.is_err());
    assert_eq!(fixture.leases(), 0);
}

#[test]
fn a_panic_after_container_placement_returns_the_lease() {
    use barge::container::{
        ContainerClass, ContainerLeaseOutcome, ContainerLeaseRequest, ContainerOwner,
    };

    let fixture = Fixture::new();
    std::fs::write(
        fixture.barge.state_dir().join("container-profiles.json"),
        serde_json::json!({"profiles": [{"name": "linux-box", "max": 1}]}).to_string(),
    )
    .unwrap();
    let request = ContainerLeaseRequest {
        profile: "linux-box".to_owned(),
        project: "fixture".to_owned(),
        owner: ContainerOwner::Checkout(fixture.repo.clone()),
        class: ContainerClass::Worker,
        hold: true,
        wait: None,
    };
    let ContainerLeaseOutcome::Leased(lease) = fixture.barge.container_lease(&request).unwrap()
    else {
        panic!("fixture container lease was not granted");
    };
    assert_eq!(fixture.barge.container_status().unwrap().len(), 1);
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _placement = GuardedResolution::new(
            &fixture.barge,
            Resolution::LocalContainer {
                lease,
                why: String::new(),
                candidates: Vec::new(),
            },
        );
        panic!("placement reporting panicked");
    }));
    assert!(panicked.is_err());
    assert_eq!(
        fixture.barge.container_status().unwrap(),
        [] as [barge::container::ContainerLeaseStatus; 0]
    );
}

#[test]
fn termination_signals_cancel_remote_builds_and_return_leases() {
    let fixture = Fixture::new();
    fixture.machine(FOREIGN);
    for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        let fake = Fake::new(Script::UntilCancelled { started: true });
        let interrupted = || fake.reported_start.load(Ordering::SeqCst).then_some(signal);
        let mut setup = Setup::new(&fake);
        setup.interrupted = &interrupted;
        let ran = setup.run(&fixture, &invocation("check", &["--platform", FOREIGN]));
        assert_eq!(ran.code(), 130, "signal {signal}: {}", ran.stderr);
        assert_eq!(fixture.leases(), 0, "signal {signal}");
    }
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
    let start = Instant::now();
    let deadline = start + Duration::from_secs(1);
    let rounds = AtomicUsize::new(0);
    let clock = || {
        if rounds.fetch_add(1, Ordering::SeqCst) >= 2 {
            deadline
        } else {
            start
        }
    };
    setup.windows.admission = Some(deadline);
    setup.clock = &clock;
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
    assert_eq!(
        ran.code(),
        128 + u8::try_from(libc::SIGTERM).unwrap(),
        "{}",
        ran.stderr
    );
    assert_eq!(fixture.leases(), 1, "only the other run's lease remains");

    // Free the slot after polling placement, even when Git setup is slow.
    let polls = AtomicUsize::new(0);
    let release = || {
        if polls.fetch_add(1, Ordering::Relaxed) == 2 {
            fixture.barge.machine_return(held.id()).unwrap();
        }
        None
    };
    let mut setup = Setup::new(&fake);
    setup.interrupted = &release;
    let ran = setup.run(&fixture, &check);
    assert_eq!(ran.code(), 0, "{}", ran.stderr);
    assert!(ran.stderr.contains(waiting), "{}", ran.stderr);
    assert!(
        ran.stderr.contains("(remote capacity); remote slot ready"),
        "{}",
        ran.stderr
    );
    assert!(ran.stderr.contains("· waited "), "{}", ran.stderr);
    assert_eq!(fixture.leases(), 0);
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
            matches!(
                ran.result,
                Ok(Dispatch::Local(LocalDispatch {
                    record: None,
                    reserved: None,
                    display: None,
                    ..
                }))
            ),
            "{platform}: {:?}",
            ran.result
        );
        assert_eq!(
            ran.stderr.matches("oxide: placement: host").count(),
            1,
            "{}",
            ran.stderr
        );
    }
    let denied = run(FOREIGN).result.unwrap_err();
    assert!(denied.contains("no matching platform"), "{denied}");
    assert!(denied.contains("run-targets.json"), "{denied}");

    fixture.targets(&serde_json::json!({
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
    assert_eq!(
        fixture.barge.container_status().unwrap(),
        [] as [barge::container::ContainerLeaseStatus; 0]
    );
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
    let Ok(Dispatch::Local(LocalDispatch {
        record: Some(local),
        reserved: None,
        ..
    })) = ran.result
    else {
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
    assert_eq!(written.source_mode, None);
    assert_eq!(written.image, None);
    let json: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert!(json.get("source_mode").is_none());
    assert!(written.finished_ms >= written.started_ms);
    record::clear(&path).unwrap();
    assert!(!path.exists());
}

struct FixedDisplayLock(LockState);

impl DisplayLock for FixedDisplayLock {
    fn lock_state(&self) -> LockState {
        self.0
    }
}

struct LabeledProbe {
    labels: Vec<String>,
}

impl RemoteStateProbe for LabeledProbe {
    fn probe(&self, _: &str) -> RemoteLiveState {
        RemoteLiveState::Awake {
            load: Some(RemoteLoad {
                mem_available_bytes: Some(16 << 30),
                ..RemoteLoad::default()
            }),
            labels: self.labels.clone(),
            run_capabilities: Vec::new(),
            run_images: Vec::new(),
            native_refusal: None,
        }
    }
}

#[test]
fn cwd_requests_skip_daemons_without_cwd_capability() {
    let fixture = Fixture::new();
    fixture.write(
        "sub/Cargo.toml",
        "[package]\nname='nested'\nversion='0.1.0'\n[workspace]\n",
    );
    fixture.write("sub/src/lib.rs", "");
    fixture.machine(FOREIGN);
    let probe = LabeledProbe { labels: Vec::new() };
    let fake = Fake::exits(0);
    let mut setup = Setup::new(&fake);
    setup.probe = &probe;
    setup.windows.admission = Some(Instant::now() + Duration::from_secs(5));

    let ran = setup
        .in_directory(&fixture.repo.join("sub"))
        .run(&fixture, &invocation("check", &["--platform", FOREIGN]));

    assert!(
        matches!(ran.result, Ok(Dispatch::Exit(124))),
        "{}",
        ran.stderr
    );
    assert!(
        ran.stderr.lines().any(|line| {
            line.starts_with("oxide: placement:") && line.contains("fake: cwd needs a newer barged")
        }),
        "{}",
        ran.stderr
    );
    assert!(fake.requests.borrow().is_empty());
    assert_eq!(fixture.leases(), 0);
}

#[test]
fn need_suffixes_parse_reach_requests_and_record_requested_platform() {
    assert!(
        crate::cli::refuse_unleased_platform("fmt", &args(&["--platform", "any+display"])).is_err()
    );
    let refused = parse_leased("ndk", &args(&["--platform", "any+display", "build"])).unwrap_err();
    assert!(refused.contains("--platform"), "{refused}");
    let tool = invocation("ndk", &["--platform", "21", "build"]);
    assert_eq!(tool.platform, None);

    // `--platform any+display` reaches RunRequest, avoids non-display remotes,
    // and records the full suffixed string in the summary and `--run-result`.
    let fixture = Fixture::new();
    fixture.targets(&serde_json::json!({
        "remote": [
            {"machine": "plain", "platform": FOREIGN, "max": 1},
            {"machine": "display-vm", "platform": FOREIGN, "max": 1, "display_only": true, "capabilities": {"display": true}}
        ]
    }));
    let record = fixture.root.join("display-result.json");
    let fake = Fake::exits(0);
    let mut setup = Setup::new(&fake);
    setup.display_lock = Some(&FixedDisplayLock(LockState::Locked));
    let ran = setup.run(
        &fixture,
        &invocation(
            "check",
            &[
                "--platform",
                "any+display",
                "--run-result",
                record.to_str().unwrap(),
            ],
        ),
    );
    assert_eq!(ran.code(), 0, "{}", ran.stderr);
    let requests = fake.requests.borrow();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].0.platform, PlatformConstraint::Any);
    assert!(requests[0].0.needs.display);
    drop(requests);
    let line = ran
        .stderr
        .lines()
        .find(|line| line.starts_with("oxide: quick · remote "))
        .unwrap();
    assert!(
        line.starts_with(&format!(
            "oxide: quick · remote {FOREIGN} (any+display) on display-vm slot 0 ·"
        )),
        "{line}"
    );
    let json: serde_json::Value = serde_json::from_slice(&std::fs::read(&record).unwrap()).unwrap();
    assert_eq!(json["requested_platform"], "any+display");
    assert_eq!(recorded(&record).machine, "display-vm");

    // An explicit exec flag forwards the label requirement into placement.
    let linux_fixture = Fixture::new();
    linux_fixture.targets(&serde_json::json!({
        "remote": [
            {"machine": "labeled", "platform": "linux-x86_64", "max": 1}
        ]
    }));
    let plain_probe = LabeledProbe { labels: Vec::new() };
    let mut setup = Setup::new(&fake);
    setup.probe = &plain_probe;
    let exec_invocation = parse_exec(&args(&[
        "--platform",
        "linux+label=oxide",
        "--",
        "cargo",
        "test",
    ]))
    .unwrap()
    .unwrap();
    let denied = setup.run(&linux_fixture, &exec_invocation).result;
    assert!(denied.is_err(), "{denied:?}");

    let fake = Fake::exits(0);
    let oxide_probe = LabeledProbe {
        labels: vec!["oxide".to_owned()],
    };
    let mut setup = Setup::new(&fake);
    setup.probe = &oxide_probe;
    let ran = setup.run(&linux_fixture, &exec_invocation);
    assert_eq!(ran.code(), 0, "{}", ran.stderr);
    let requests = fake.requests.borrow();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].0.platform,
        PlatformConstraint::Os("linux".to_owned())
    );
    assert_eq!(requests[0].0.needs.labels, vec!["oxide".to_owned()]);
    assert!(
        ran.stderr.contains("linux-x86_64 (linux+label=oxide)"),
        "{}",
        ran.stderr
    );
}

#[test]
fn host_display_placement_holds_display_lease_and_records_suffixed_platform() {
    let fixture = Fixture::new();
    fixture.targets(&serde_json::json!({
        "host": {"display": true}
    }));
    let path = fixture.root.join("host-display.json");
    let fake = Fake::exits(0);
    let mut setup = Setup::new(&fake);
    setup.display_lock = Some(&FixedDisplayLock(LockState::Unlocked));
    let ran = setup.run(
        &fixture,
        &invocation(
            "check",
            &[
                "--platform",
                "any+display",
                "--run-result",
                path.to_str().unwrap(),
            ],
        ),
    );
    assert!(
        ran.stderr.contains("oxide: placement: local display"),
        "{}",
        ran.stderr
    );
    let Ok(Dispatch::Local(mut local)) = ran.result else {
        panic!("expected host display placement");
    };
    assert_eq!(local.requested_platform.as_deref(), Some("any+display"));
    assert!(local.display.is_some());
    assert_eq!(
        fixture.leases(),
        1,
        "host display lease stays held during run"
    );
    local
        .record
        .take()
        .unwrap()
        .finish(RunOutcome::Exited { code: 0 }, Some(Instant::now()))
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(json["requested_platform"], "any+display");
    assert_eq!(recorded(&path).machine, "local");

    local.display.take().unwrap().give_back();
    assert_eq!(fixture.leases(), 0, "host display lease returned after run");

    // When the host console is locked and no remote display exists, placement denies.
    let mut locked_setup = Setup::new(&fake);
    locked_setup.display_lock = Some(&FixedDisplayLock(LockState::Locked));
    let denied = locked_setup
        .run(
            &fixture,
            &invocation("check", &["--platform", "any+display"]),
        )
        .result
        .unwrap_err();
    assert!(
        denied.contains("no display available (host locked)"),
        "{denied}"
    );
}

#[test]
fn display_only_target_with_unknown_field_is_skipped_and_named_in_placement_why() {
    let fixture = Fixture::new();
    fixture.targets(&serde_json::json!({
        "future_top_level": {"enabled": true},
        "remote": [
            {
                "machine": "display-vm",
                "platform": FOREIGN,
                "max": 1,
                "display_only": true,
                "capabilities": {"display": true},
                "wake_timeout_s": 90
            },
            {"machine": "worker", "platform": FOREIGN, "max": 1}
        ]
    }));
    let fake = Fake::exits(0);
    let ran = Setup::new(&fake).run(&fixture, &invocation("check", &["--platform", "any"]));
    assert_eq!(ran.code(), 0, "{}", ran.stderr);
    assert_eq!(fake.requests.borrow().len(), 1);
    let placement = ran
        .stderr
        .lines()
        .find(|line| line.starts_with("oxide: placement: "))
        .unwrap();
    assert!(placement.contains("worker: 1 of 1 free"), "{placement}");
    assert!(placement.contains("display-vm"), "{placement}");
    assert!(
        placement.contains("run-targets field \"wake_timeout_s\" needs a newer Barge"),
        "{placement}"
    );

    // When only the unreadable display-only target exists, `any` resolves to host
    // and still names the skipped entry once on `oxide: placement:`.
    fixture.targets(&serde_json::json!({
        "remote": [
            {
                "machine": "display-vm",
                "platform": FOREIGN,
                "max": 1,
                "display_only": true,
                "capabilities": {"display": true},
                "wake_timeout_s": 90
            }
        ]
    }));
    let ran = Setup::new(&fake).run(&fixture, &invocation("check", &["--platform", "any"]));
    assert!(
        matches!(ran.result, Ok(Dispatch::Local(_))),
        "{}",
        ran.stderr
    );
    let placement = ran
        .stderr
        .lines()
        .find(|line| line.starts_with("oxide: placement: "))
        .unwrap();
    assert_eq!(placement.matches("display-vm").count(), 1, "{placement}");
    assert!(
        placement.contains("run-targets field \"wake_timeout_s\" needs a newer Barge"),
        "{placement}"
    );
}

#[test]
fn machines_json_with_unknown_fields_loads_and_preserves_them_on_rewrite() {
    let fixture = Fixture::new();
    let machines_path = fixture.barge.state_dir().join("machines.json");
    std::fs::write(
        &machines_path,
        serde_json::json!({
            "schema": barge_machine::REGISTRY_SCHEMA,
            "future_registry_setting": {"mode": "auto"},
            "machines": [
                {
                    "name": "bazzite",
                    "hostname": "bazzite.local",
                    "tailscale_name": null,
                    "mac": "00:11:22:33:44:55",
                    "broadcast": "255.255.255.255",
                    "port": 9,
                    "wake_timeout_s": 90,
                    "future_machine_field": {"keep": true}
                }
            ]
        })
        .to_string(),
    )
    .unwrap();
    let registry = barge_machine::Registry::open_read_only(fixture.barge.state_dir()).unwrap();
    let listed = registry.list().unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].name(), "bazzite");
    assert_eq!(listed[0].wake_timeout_s(), Some(90));

    registry
        .update("bazzite", |machine| {
            *machine = machine.clone().with_daemon_port(7422)?;
            Ok(())
        })
        .unwrap();
    let rewritten: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&machines_path).unwrap()).unwrap();
    assert_eq!(
        rewritten["future_registry_setting"],
        serde_json::json!({"mode": "auto"})
    );
    assert_eq!(
        rewritten["machines"][0]["future_machine_field"],
        serde_json::json!({"keep": true})
    );
    assert_eq!(rewritten["machines"][0]["daemon_port"], 7422);
}

#[test]
fn prestart_failure_refuses_local_fallback_when_needs_are_unmet() {
    let fixture = Fixture::new();
    let platform = host_platform();
    fixture.targets(&serde_json::json!({
        "remote": [
            {
                "machine": "gpu-box",
                "platform": &platform,
                "max": 1,
                "capabilities": {"gpu": true, "vram_gib": 8, "display": true}
            }
        ]
    }));
    let record = fixture.root.join("unmet-fallback.json");

    // `any+gpu` matches the host platform, but the host cannot meet `+gpu`.
    let fake = Fake::fails();
    let ran = Setup::new(&fake).run(
        &fixture,
        &invocation(
            "check",
            &[
                "--platform",
                "any+gpu",
                "--run-result",
                record.to_str().unwrap(),
            ],
        ),
    );
    assert_eq!(ran.code(), 75, "{}", ran.stderr);
    assert!(
        !ran.stderr.contains("running locally instead"),
        "{}",
        ran.stderr
    );
    assert!(
        ran.stderr
            .contains("local fallback unavailable: unmet capability"),
        "{}",
        ran.stderr
    );
    assert!(matches!(
        recorded(&record).outcome,
        RunOutcome::Infrastructure { .. }
    ));
    assert_eq!(fixture.leases(), 0);

    // `any+label=oxide` also fails at Preparing without falling back to host.
    let mut prepare_fail = Fake::exits(101);
    prepare_fail.failed_stage = Some(RunStage::Preparing);
    let oxide_probe = LabeledProbe {
        labels: vec!["oxide".to_owned()],
    };
    let mut setup = Setup::new(&prepare_fail);
    setup.probe = &oxide_probe;
    let ran = setup.run(
        &fixture,
        &invocation(
            "check",
            &[
                "--platform",
                "any+label=oxide",
                "--run-result",
                record.to_str().unwrap(),
            ],
        ),
    );
    assert_eq!(ran.code(), 75, "{}", ran.stderr);
    assert!(
        !ran.stderr.contains("running locally instead"),
        "{}",
        ran.stderr
    );
    assert!(
        ran.stderr
            .contains("local fallback unavailable: unmet capability"),
        "{}",
        ran.stderr
    );
    assert_eq!(recorded(&record).failed_stage, Some(RunStage::Preparing));
    assert_eq!(fixture.leases(), 0);

    // `any+display` does not fall back when the host declares no display target.
    let fake = Fake::fails();
    let mut setup = Setup::new(&fake);
    setup.display_lock = Some(&FixedDisplayLock(LockState::Unlocked));
    let ran = setup.run(
        &fixture,
        &invocation("check", &["--platform", "any+display"]),
    );
    assert_eq!(ran.code(), 75, "{}", ran.stderr);
    assert!(
        !ran.stderr.contains("running locally instead"),
        "{}",
        ran.stderr
    );
    assert!(
        ran.stderr
            .contains("local fallback unavailable: no display available"),
        "{}",
        ran.stderr
    );
    assert_eq!(fixture.leases(), 0);
}

#[test]
fn prestart_failure_with_display_acquires_and_holds_host_display_lease() {
    let fixture = Fixture::new();
    let platform = host_platform();
    fixture.targets(&serde_json::json!({
        "host": {"display": true},
        "remote": [
            {
                "machine": "display-vm",
                "platform": &platform,
                "max": 1,
                "display_only": true,
                "capabilities": {"display": true}
            }
        ]
    }));
    let record = fixture.root.join("display-fallback.json");

    // The host console is unlocked, yet `display-vm` is tried first. It fails at
    // Preparing, and the unlocked host display takes the fallback.
    let mut fake = Fake::exits(101);
    fake.failed_stage = Some(RunStage::Preparing);
    let mut setup = Setup::new(&fake);
    setup.display_lock = Some(&FixedDisplayLock(LockState::Unlocked));
    let ran = setup.run(
        &fixture,
        &invocation(
            "check",
            &[
                "--platform",
                "any+display",
                "--run-result",
                record.to_str().unwrap(),
            ],
        ),
    );
    assert!(
        ran.stderr
            .contains("failed at Preparing: exited 101; running locally instead"),
        "{}",
        ran.stderr
    );
    assert_eq!(
        fake.requests.borrow().len(),
        1,
        "the remote display target goes first"
    );
    let Ok(Dispatch::Local(mut local)) = ran.result else {
        panic!("expected local display fallback: {:?}", ran.result);
    };
    assert!(local.display.is_some(), "host display lease must be held");
    assert_eq!(local.requested_platform.as_deref(), Some("any+display"));
    let leases = fixture.barge.machine_status().unwrap().leases;
    assert_eq!(leases.len(), 1);
    assert_eq!(leases[0].machine, "host display");
    assert!(!record.exists(), "the remote failure is not the record");

    // While the host display lease is held, a second `any+display` fallback
    // must see `host busy` and refuse rather than stealing the display.
    let fake_second = Fake::fails();
    let mut setup_second = Setup::new(&fake_second);
    setup_second.display_lock = Some(&FixedDisplayLock(LockState::Unlocked));
    let busy = setup_second.run(
        &fixture,
        &invocation("check", &["--platform", "any+display"]),
    );
    assert_eq!(busy.code(), 75, "{}", busy.stderr);
    assert!(
        busy.stderr
            .contains("local fallback unavailable: no display available (host busy)"),
        "{}",
        busy.stderr
    );

    local
        .record
        .take()
        .unwrap()
        .finish(RunOutcome::Exited { code: 0 }, Some(Instant::now()))
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&std::fs::read(&record).unwrap()).unwrap();
    assert_eq!(json["requested_platform"], "any+display");
    assert_eq!(recorded(&record).machine, "local");

    local.display.take().unwrap().give_back();
    assert_eq!(fixture.leases(), 0, "host display lease returned after run");
}

#[test]
fn nested_launchers_keep_caller_directory_and_toolchain_selection() {
    let fixture = Fixture::new();
    let sub = "sub space;$(touch injected)";
    fixture.write(
        &format!("{sub}/Cargo.toml"),
        "[package]\nname='nested'\nversion='0.1.0'\n[workspace]\n",
    );
    fixture.write(
        &format!("{sub}/rust-toolchain.toml"),
        "[toolchain]\nchannel='stable'\n",
    );
    fixture.write(&format!("{sub}/.cargo/config.toml"), "[build]\njobs=1\n");
    let command = build_in(
        &fixture,
        sub,
        &invocation(
            "check",
            &[
                "--manifest-path",
                "Cargo.toml",
                "--config",
                "source.vendor.directory='vendor'",
            ],
        ),
        &[],
    )
    .unwrap();
    assert_eq!(
        command::working_directory(&fixture.repo, &fixture.repo.join(sub)).unwrap(),
        Some(sub.to_owned())
    );
    assert!(!command.env.contains_key("RUSTUP_TOOLCHAIN"));
    assert!(command
        .argv
        .windows(2)
        .any(|w| w == ["--manifest-path", &format!("../{sub}/Cargo.toml")]));
    assert!(command
        .prepare
        .windows(2)
        .any(|w| w == ["--config", "source.vendor.directory='vendor'"]));
    let launch = command::launch_prepare(&command.prepare);
    assert_eq!(launch.len(), command.prepare.len() + 4);
    assert!(launch[2].contains("exec \"$@\""));
    assert!(!launch[2].contains("cd "));
    assert_eq!(command.argv[..4], ["oxide", "check", "--profile", "quick"]);
    assert!(!fixture.repo.join("injected").exists());
    let root = build_in(&fixture, "", &invocation("check", &[]), &[]).unwrap();
    assert_eq!(root.env["RUSTUP_TOOLCHAIN"], LOCAL_RELEASE);
}

#[test]
fn a_platform_build_derives_a_cross_binary_and_publishes_it_executable() {
    use barge::run::OutputStatus::Collected;
    use std::os::unix::fs::PermissionsExt;

    const TARGET: &str = "aarch64-unknown-linux-gnu";
    let fixture = Fixture::new();
    fixture.machine(FOREIGN);
    let output = format!("target/{TARGET}/release/app");
    let result_path = fixture.root.join("build.json");
    let mut fake = Fake::exits(0);
    fake.artifacts = vec![(Collected, b"binary"), (Collected, b"1")];
    fixture.write("src/main.rs", "fn main() {}");
    let ran = Setup::new(&fake).run(
        &fixture,
        &invocation(
            "build",
            &[
                "--platform",
                FOREIGN,
                "--release",
                "--target",
                TARGET,
                "--glibc",
                "2.35",
                "--run-result",
                result_path.to_str().unwrap(),
            ],
        ),
    );
    assert_eq!(ran.code(), 0, "{}", ran.stderr);
    let binary = fixture.repo.join(&output);
    assert_eq!(std::fs::read(&binary).unwrap(), b"binary");
    assert_eq!(
        std::fs::metadata(binary).unwrap().permissions().mode() & 0o777,
        0o755
    );
    let requests = fake.requests.borrow();
    let request = &requests[0].0;
    let remote = format!(".oxide-build-outputs/{output}");
    assert_eq!(request.outputs[0].path, remote);
    assert!(request.outputs_max_bytes.unwrap() < 1 << 30);
    assert_eq!(request.command[1], BUILD_COMMAND);
    let command: serde_json::Value = serde_json::from_str(&request.command[2]).unwrap();
    assert_eq!(
        command["args"],
        serde_json::json!([
            "--bin",
            "app",
            "--profile",
            "release",
            "--glibc",
            "2.35",
            "--target",
            TARGET
        ])
    );
    let prepare = request.prepare.as_ref().unwrap();
    assert_eq!(prepare[1], BUILD_PREPARE);
    assert_eq!(prepare[2], request.command[2]);
    assert_eq!(&prepare[3..], &["cargo", "fetch"]);
    let record: serde_json::Value =
        serde_json::from_slice(&std::fs::read(result_path).unwrap()).unwrap();
    assert_eq!(record["outputs"][0]["status"], "collected");
    assert_eq!(record["artifact_paths"][remote], output);
    assert_eq!(fixture.leases(), 0);
}

#[test]
fn a_platform_build_returns_explicit_workspace_relative_outputs() {
    use barge::run::OutputStatus::Collected;
    let fixture = Fixture::new();
    fixture.machine(FOREIGN);
    fixture.write(
        "nested/Cargo.toml",
        "[package]\nname = 'data'\nversion = '0.1.0'\n[workspace]\n",
    );
    fixture.write("nested/src/lib.rs", "");
    fixture.write("nested/.gitignore", "dist/\n");
    let mut fake = Fake::exits(0);
    fake.artifacts = vec![
        (Collected, b"archive"),
        (Collected, b"shared object"),
        (Collected, b"00"),
    ];
    let ran = Setup::new(&fake).run(
        &fixture,
        &invocation(
            "build",
            &[
                "--platform",
                FOREIGN,
                "--manifest-path",
                "nested/Cargo.toml",
                "--lib",
                "--artifact",
                "dist/data.a",
                "--artifact=target/debug/libdata.so",
            ],
        ),
    );
    assert_eq!(ran.code(), 0, "{}", ran.stderr);
    assert_eq!(
        std::fs::read(fixture.repo.join("nested/dist/data.a")).unwrap(),
        b"archive"
    );
    assert_eq!(
        std::fs::read(fixture.repo.join("nested/target/debug/libdata.so")).unwrap(),
        b"shared object"
    );
    let requests = fake.requests.borrow();
    assert_eq!(requests[0].0.outputs[0].path, "nested/dist/data.a");
    assert_eq!(
        requests[0].0.outputs[1].path,
        ".oxide-build-outputs/target/debug/libdata.so"
    );
}

#[test]
fn ambiguous_binaries_and_unsafe_artifact_paths_refuse_before_placement() {
    let fixture = Fixture::new();
    fixture.machine(FOREIGN);
    fixture.write("src/bin/alpha.rs", "fn main() {}");
    fixture.write("src/bin/beta.rs", "fn main() {}");
    let fake = Fake::exits(0);
    for (extra, expected) in [
        (&[][..], "Available binaries: alpha, beta"),
        (&["--artifact", "../elsewhere"], "relative path"),
        (&["--artifact", "target/debug/*.a"], "expected a final file"),
        (
            &["--artifact", "target/debug/deps/libdata.a"],
            "expected a final file",
        ),
        (&["--artifact", "src/lib.rs"], "Git's ignore rules"),
    ] {
        let mut options = vec!["--platform", FOREIGN];
        options.extend(extra);
        let ran = Setup::new(&fake).run(&fixture, &invocation("build", &options));
        let reason = ran.result.unwrap_err();
        assert!(reason.contains(expected), "{reason}");
        assert!(fake.requests.borrow().is_empty());
        assert!(ran.stderr.is_empty(), "{}", ran.stderr);
        assert_eq!(fixture.leases(), 0);
    }
    fixture.machine(&host_platform());
    let ran = Setup::new(&fake).run(&fixture, &invocation("build", &["--platform", "any"]));
    assert!(ran
        .result
        .unwrap_err()
        .contains("Available binaries: alpha, beta"));
    assert!(fake.requests.borrow().is_empty());
    assert!(ran.stderr.is_empty(), "{}", ran.stderr);
    assert_eq!(fixture.leases(), 0);
}

#[test]
fn configured_targets_require_a_remote_artifact_layout_before_placement() {
    use barge::run::OutputStatus::Collected;

    let fixture = Fixture::new();
    fixture.machine(FOREIGN);
    let mut fake = Fake::exits(0);
    fake.artifacts = vec![(Collected, b"binary"), (Collected, b"1")];
    let ran = Setup::new(&fake).run(
        &fixture,
        &invocation(
            "build",
            &[
                "--platform",
                FOREIGN,
                "--bin",
                "app",
                "--config",
                "build.target='wasm32-unknown-unknown'",
            ],
        ),
    );
    let reason = ran.result.unwrap_err();
    assert!(reason.contains("--config sets build.target"), "{reason}");

    fixture.write(
        ".cargo/config.toml",
        "[build]\ntarget = ['wasm32-unknown-unknown']\n",
    );
    let ran = Setup::new(&fake).run(
        &fixture,
        &invocation("build", &["--platform", FOREIGN, "--bin", "app"]),
    );
    let reason = ran.result.unwrap_err();
    assert!(
        reason.contains(".cargo/config.toml sets build.target"),
        "{reason}"
    );
    assert!(reason.contains("--target explicitly"), "{reason}");
    assert!(fake.requests.borrow().is_empty());
    assert_eq!(fixture.leases(), 0);

    let ran = Setup::new(&fake).run(
        &fixture,
        &invocation(
            "build",
            &[
                "--platform",
                FOREIGN,
                "--bin",
                "app",
                "--target",
                "aarch64-unknown-linux-gnu",
            ],
        ),
    );
    assert_eq!(ran.code(), 0, "{}", ran.stderr);
    assert_eq!(
        fake.requests.borrow()[0].0.outputs[0].path,
        ".oxide-build-outputs/target/aarch64-unknown-linux-gnu/debug/app",
    );
}

#[test]
fn a_platform_build_names_each_non_collected_status_and_fails() {
    use barge::run::OutputStatus::{
        Collected, Missing, NotRegular, OutsideTree, TooLarge, Unknown, Unreadable,
    };
    for (status, expected) in [
        (Missing, "missing"),
        (TooLarge, "too_large"),
        (NotRegular, "not_regular"),
        (OutsideTree, "outside_tree"),
        (Unreadable, "unreadable"),
        (Unknown, "unknown"),
    ] {
        let fixture = Fixture::new();
        fixture.machine(FOREIGN);
        let mut fake = Fake::exits(0);
        fake.artifacts = vec![(Collected, b"first"), (status, b""), (Collected, b"11")];
        let ran = Setup::new(&fake).run(
            &fixture,
            &invocation(
                "build",
                &["--platform", FOREIGN, "--bin", "alpha", "--bin", "beta"],
            ),
        );
        assert_eq!(ran.code(), 1);
        assert!(
            ran.stderr
                .contains(&format!("target/debug/beta\": {expected}")),
            "{}",
            ran.stderr
        );
        assert!(!fixture.repo.join("target").exists());
        assert_eq!(fixture.leases(), 0);
    }
}

#[test]
fn a_bad_second_fetch_leaves_existing_and_absent_destinations_intact() {
    use barge::run::OutputStatus::Collected;
    for fault in [FetchFault::Digest, FetchFault::Size, FetchFault::Transport] {
        let fixture = Fixture::new();
        fixture.machine(FOREIGN);
        fixture.write("target/debug/alpha", "previous build");
        let mut fake = Fake::exits(0);
        fake.artifacts = vec![
            (Collected, b"first"),
            (Collected, b"second"),
            (Collected, b"11"),
        ];
        fake.fetch_fault = Some(fault);
        let ran = Setup::new(&fake).run(
            &fixture,
            &invocation(
                "build",
                &["--platform", FOREIGN, "--bin", "alpha", "--bin", "beta"],
            ),
        );
        assert_eq!(ran.code(), 1);
        assert!(
            ran.stderr.contains("target/debug/beta\": fetch failed"),
            "{}",
            ran.stderr
        );
        if matches!(fault, FetchFault::Digest | FetchFault::Size) {
            assert!(
                ran.stderr.contains("size or digest differs"),
                "{}",
                ran.stderr
            );
        }
        assert_eq!(
            std::fs::read(fixture.repo.join("target/debug/alpha")).unwrap(),
            b"previous build"
        );
        assert!(!fixture.repo.join("target/debug/beta").exists());
        assert_eq!(fixture.leases(), 0);
    }
}

#[test]
fn misplaced_cross_build_is_an_ordinary_refusal_even_when_the_host_matches() {
    let fixture = Fixture::new();
    fixture.machine(&host_platform());
    let mut fake = Fake::exits(i32::from(super::artifacts::NOT_READY));
    fake.failed_stage = Some(RunStage::Preparing);
    fake.output = vec![(
        Pipe::Stderr,
        b"run `rustup target add --toolchain pinned aarch64-unknown-linux-gnu`\n",
    )];
    let ran = Setup::new(&fake).run(
        &fixture,
        &invocation(
            "build",
            &[
                "--platform",
                "any",
                "--target",
                "aarch64-unknown-linux-gnu",
                "--bin",
                "app",
            ],
        ),
    );
    assert_eq!(ran.code(), 1, "{}", ran.stderr);
    assert!(
        ran.stderr.contains("build readiness refused on fake"),
        "{}",
        ran.stderr
    );
    assert!(
        ran.stderr.contains("rustup target add --toolchain pinned"),
        "{}",
        ran.stderr
    );
    assert!(!ran.stderr.contains("running locally"), "{}", ran.stderr);
    assert_eq!(fixture.leases(), 0);
}

#[test]
fn a_platform_cross_build_publishes_into_converted_root_checkout_cross_target_link() {
    use barge::run::OutputStatus::Collected;
    use std::os::unix::fs::{symlink, PermissionsExt};

    const TARGET: &str = "aarch64-unknown-linux-gnu";
    let fixture = Fixture::new();
    fixture.write(".gitignore", "ignored.txt\n/target\n/.oxide-outputs/\n");
    fixture.write("src/main.rs", "fn main() {}\n");
    fixture.commit();
    fixture.machine(FOREIGN);

    let pool_dir = fixture.root.join("pool");
    let pool = crate::store::Store::for_tests(&pool_dir);
    let registration = crate::removable::Registration {
        payload_dir: "oxide-pool".to_owned(),
        outputs_dir: "oxide-outputs".to_owned(),
        version: crate::removable::REGISTRATION_VERSION,
        mount_point: fixture.root.join("absent-volume"),
        volume_uuid: "11111111-2222-3333-4444-555555555555".to_owned(),
        container_uuid: "66666666-7777-8888-9999-000000000000".to_owned(),
        reserve_bytes: 1,
        cap_bytes: 1 << 30,
        quota_bytes: None,
        capacity_bytes: None,
        registered_ms: 1,
        mode: crate::removable::DriveMode::Permanent,
    };
    let reg_path = pool.control().join("removable.json");
    std::fs::write(&reg_path, serde_json::to_vec(&registration).unwrap()).unwrap();
    std::fs::set_permissions(&reg_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(
        crate::outputs::adopt_checkout_for_tests(&pool, &fixture.repo).unwrap(),
        0
    );

    let open_store = || Ok(Some(crate::store::Store::for_tests(&pool_dir)));

    // First remote cross build on the converted checkout: creates the new
    // cross-target member link into the owned root and publishes there.
    let mut fake = Fake::exits(0);
    fake.artifacts = vec![(Collected, b"first-cross"), (Collected, b"1")];
    let ran = Setup::new(&fake).with_output_store(&open_store).run(
        &fixture,
        &invocation(
            "build",
            &[
                "--platform",
                FOREIGN,
                "--release",
                "--target",
                TARGET,
                "--glibc",
                "2.35",
                "--bin",
                "app",
            ],
        ),
    );
    assert_eq!(ran.code(), 0, "{}", ran.stderr);
    let owned_dir = fixture
        .repo
        .join(".oxide-outputs/local")
        .join(TARGET)
        .join("release");
    let link = fixture.repo.join("target").join(TARGET).join("release");
    assert_eq!(std::fs::read_link(&link).unwrap(), owned_dir);
    let binary = owned_dir.join("app");
    assert_eq!(std::fs::read(&binary).unwrap(), b"first-cross");
    assert_eq!(
        std::fs::metadata(&binary).unwrap().permissions().mode() & 0o777,
        0o755
    );

    // Second remote cross build with the cross-target member link already in
    // place: publishes through the existing owned link without ENOTDIR.
    let mut fake = Fake::exits(0);
    fake.artifacts = vec![(Collected, b"second-cross"), (Collected, b"1")];
    let ran = Setup::new(&fake).with_output_store(&open_store).run(
        &fixture,
        &invocation(
            "build",
            &[
                "--platform",
                FOREIGN,
                "--release",
                "--target",
                TARGET,
                "--glibc",
                "2.35",
                "--bin",
                "app",
            ],
        ),
    );
    assert_eq!(ran.code(), 0, "{}", ran.stderr);
    assert_eq!(std::fs::read(&binary).unwrap(), b"second-cross");

    // Foreign symlink at another cross-target member refuses clearly without
    // following it or returning a bare ENOTDIR.
    let foreign = fixture.root.join("foreign");
    std::fs::create_dir(&foreign).unwrap();
    let foreign_link = fixture.repo.join("target/x86_64-unknown-linux-gnu/release");
    std::fs::create_dir_all(foreign_link.parent().unwrap()).unwrap();
    symlink(&foreign, &foreign_link).unwrap();
    let mut fake = Fake::exits(0);
    fake.artifacts = vec![(Collected, b"blocked"), (Collected, b"1")];
    let ran = Setup::new(&fake).with_output_store(&open_store).run(
        &fixture,
        &invocation(
            "build",
            &[
                "--platform",
                FOREIGN,
                "--release",
                "--target",
                "x86_64-unknown-linux-gnu",
                "--bin",
                "app",
            ],
        ),
    );
    assert_eq!(ran.code(), 1, "{}", ran.stderr);
    assert!(ran.stderr.contains("symlink"), "{}", ran.stderr);
    assert!(!ran.stderr.contains("Not a directory"), "{}", ran.stderr);
    assert!(!foreign.join("app").exists());
}
