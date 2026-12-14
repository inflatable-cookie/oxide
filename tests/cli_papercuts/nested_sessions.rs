use super::{fake_cargo, private_env, Scratch, OXIDE};
use serde_json::Value;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output};
use std::thread;
use std::time::{Duration, Instant};

const TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

/// Admission bound for a nested command that must succeed. The scenarios never
/// contend for these commands, so their outcome does not depend on speed. The
/// bound only ends a command that a regression has stranded. It sits far above
/// the cold setup seen on a loaded host (about 31 s), which the earlier 5-10 s
/// bounds did not.
const SUCCESS_ADMISSION: &str = "60s";

/// Execution window for an outer `exec` that hosts a scenario. Each wait in a
/// scenario ends when its process reaches the next step or exits, so this
/// window is the only bound on the scenario. It covers first-use pool creation
/// and every cold slot the scenario starts.
const OUTER_WINDOW: &str = "120s";

/// Poll interval for gate and status waits.
const POLL: Duration = Duration::from_millis(20);

/// Backstop for teardown only: how long a released process may take to exit
/// before it is killed. The outer window already ends every scenario process.
const TEARDOWN_BOUND: Duration = Duration::from_secs(150);

/// Gates the scenario shells and the fake Cargo wait on. Teardown writes them
/// all, so a waiting process proceeds to its end.
const GATES: [&str; 8] = [
    "outer.build",
    "outer.done",
    "second.build",
    "other.done",
    "first.done",
    "second.done",
    "release.held",
    "release.expire",
];

struct Fixture {
    scratch: Scratch,
    checkout: PathBuf,
    bin: PathBuf,
    pool: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let scratch = Scratch::new("cli-papercuts");
        let checkout = scratch.path().join("app");
        fs::create_dir(&checkout).unwrap();
        let manifest = checkout.join("Cargo.toml");
        fs::write(
            &manifest,
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        let (bin, _) = fake_cargo(scratch.path(), &manifest);
        let pool = scratch.path().join("pool");
        Self {
            scratch,
            checkout,
            bin,
            pool,
        }
    }

    fn command(&self) -> Command {
        let mut command = private_env(self.scratch.path(), &self.bin, &self.pool);
        command
            .current_dir(&self.checkout)
            .env("OXIDE_TASK_SCRATCH_ROOT", self.scratch.path())
            .env("OXIDE_MAX_ACTIVE", "1");
        command
    }

    fn assert_idle_slots(&self, count: usize) {
        let control = self.pool.join(oxide_storage::lease::MANAGED_NAME);
        let state: Value =
            serde_json::from_slice(&fs::read(control.join("state.json")).unwrap()).unwrap();
        let records = state["records"].as_array().unwrap();
        assert_eq!(records.len(), count, "{records:?}");
        assert!(
            records.iter().all(|record| record["phase"] == "idle"),
            "{records:?}"
        );
        assert_eq!(state["tickets"].as_array().unwrap().len(), 0);
    }

    fn install_blocking_cargo(&self) -> PathBuf {
        let other = self.scratch.path().join("other");
        fs::create_dir(&other).unwrap();
        fs::copy(self.checkout.join("Cargo.toml"), other.join("Cargo.toml")).unwrap();
        fs::write(
            self.bin.join("cargo"),
            r#"#!/bin/sh
            case "$1" in
              locate-project) echo "$PWD/Cargo.toml" ;;
              check)
                if [ "${CRASH_BUILD:-}" = 1 ]; then
                    kill -KILL "$PPID"
                elif [ -n "${BUILD_GATE:-}" ]; then
                    touch "$BUILD_GATE.ready"
                    while [ ! -f "$BUILD_GATE.done" ]; do sleep 0.02; done
                fi
                ;;
            esac
            "#,
        )
        .unwrap();
        other
    }

    fn status(&self) -> String {
        let output = self.command().arg("status").output().unwrap();
        assert!(output.status.success(), "{}", stderr(&output));
        String::from_utf8(output.stdout).unwrap()
    }

    fn signal(&self, name: &str) {
        fs::write(self.scratch.path().join(name), "").unwrap();
    }

    /// Start a command owned by the test. Its handle is released and reaped
    /// before the fixture is removed, even if an assertion panics first.
    fn spawn(&self, command: &mut Command) -> Running<'_> {
        let child = command.spawn().unwrap();
        Running {
            fixture: self,
            child: Some(child),
        }
    }

    /// Wait until `gate` exists. The wait ends early, and fails, if `process`
    /// exits first. No test deadline depends on speed: the process's own
    /// budgets bound how long it can run.
    fn await_gate(&self, gate: &str, process: &mut Running<'_>) {
        loop {
            if self.scratch.path().join(gate).exists() {
                return;
            }
            if let Some(status) = process.exited() {
                panic!("{gate}: the process ended ({status}) before reaching it");
            }
            thread::sleep(POLL);
        }
    }

    /// Wait until `oxide status` shows `expected`, bounded like [`Self::await_gate`].
    fn await_status(&self, process: &mut Running<'_>, expected: &str) {
        loop {
            if self.status().contains(expected) {
                return;
            }
            if let Some(status) = process.exited() {
                panic!("{expected:?}: the process ended ({status}) before the status showed it");
            }
            thread::sleep(POLL);
        }
    }

    /// Release every gate so waiting shells and fake Cargo runs can end.
    fn release_gates(&self) {
        for gate in GATES {
            let _ = fs::write(self.scratch.path().join(gate), "");
        }
    }
}

/// A process the test started. Dropping it before it ends releases its gates,
/// waits for it, and kills it only if it is still alive after
/// [`TEARDOWN_BOUND`]. The fixture is therefore never removed while a process
/// it started is still running.
struct Running<'a> {
    fixture: &'a Fixture,
    child: Option<Child>,
}

impl Running<'_> {
    fn id(&self) -> u32 {
        self.child.as_ref().unwrap().id()
    }

    fn exited(&mut self) -> Option<ExitStatus> {
        self.child.as_mut().unwrap().try_wait().unwrap()
    }

    /// Wait for the process to end and return its status.
    fn finish(mut self) -> ExitStatus {
        self.child.take().unwrap().wait().unwrap()
    }
}

impl Drop for Running<'_> {
    fn drop(&mut self) {
        let Some(mut child) = self.child.take() else {
            return;
        };
        if matches!(child.try_wait(), Ok(None)) {
            self.fixture.release_gates();
            let until = Instant::now() + TEARDOWN_BOUND;
            while matches!(child.try_wait(), Ok(None)) && Instant::now() < until {
                thread::sleep(POLL);
            }
            if matches!(child.try_wait(), Ok(None)) {
                let _ = child.kill();
            }
        }
        let _ = child.wait();
    }
}

#[test]
fn idle_exec_yields_and_concurrent_nested_builds_share_one_permit() {
    let fixture = Fixture::new();
    let other = fixture.install_blocking_cargo();
    let mut outer = fixture.spawn(
        fixture
            .command()
            .env("GATES", fixture.scratch.path())
            .args([
                "exec",
                "--execution-budget",
                OUTER_WINDOW,
                "--",
                "/bin/sh",
                "-ec",
                r#"
            touch "$GATES/outer.ready"
            while [ ! -f "$GATES/outer.build" ]; do sleep 0.02; done
            if "$1" check --admission-budget 500ms; then exit 99; else
                test "$?" -eq 124
            fi
            touch "$GATES/deadline.done"
            BUILD_GATE="$GATES/first" "$1" check --admission-budget 60s &
            first=$!
            while [ ! -f "$GATES/second.build" ]; do sleep 0.02; done
            BUILD_GATE="$GATES/second" "$1" exec -- "$1" check --admission-budget 60s &
            second=$!
            wait "$first"
            touch "$GATES/first.returned"
            wait "$second"
            touch "$GATES/second.returned"
            while [ ! -f "$GATES/outer.done" ]; do sleep 0.02; done
            "#,
                "outer",
            ])
            .arg(OXIDE.as_path()),
    );
    let idle = "held by exec /bin/sh (slot custody only; no host build permit)";
    let borrowed = "held by exec /bin/sh (host build permit borrowed)";
    fixture.await_gate("outer.ready", &mut outer);
    fixture.await_status(&mut outer, idle);

    // The holder has no execution budget. A budget would start when its fake
    // Cargo child starts and could expire during the hold, releasing the permit
    // before the test does. It ends when the test writes `other.done`, or when
    // teardown releases its gate after a failed assertion.
    let mut unrelated = fixture.spawn(
        fixture
            .command()
            .current_dir(&other)
            .env("BUILD_GATE", fixture.scratch.path().join("other"))
            .args(["check", "--admission-budget", SUCCESS_ADMISSION]),
    );
    fixture.await_gate("other.ready", &mut unrelated);
    fixture.signal("outer.build");
    // The 500 ms check must expire while `unrelated` holds the host permit. The
    // holder stays alive until `other.done`, so the expiry does not depend on
    // how long cold setup takes. Then `deadline.done` is written.
    fixture.await_gate("deadline.done", &mut outer);
    let waiter = format!("recorded lease-ticket waiter PID {}", outer.id());
    fixture.await_status(&mut outer, &waiter);
    assert!(!fixture.scratch.path().join("first.ready").exists());
    assert!(fixture.status().contains(idle));

    fixture.signal("other.done");
    assert!(unrelated.finish().success());
    fixture.await_gate("first.ready", &mut outer);
    assert!(fixture.status().contains(borrowed));
    fixture.signal("second.build");
    fixture.await_gate("second.ready", &mut outer);
    fixture.signal("first.done");
    fixture.await_gate("first.returned", &mut outer);
    assert!(fixture.status().contains(borrowed));
    // `second` still holds the shared borrow, so this command cannot admit.
    let blocked = fixture
        .command()
        .current_dir(&other)
        .args(["check", "--admission-budget", "750ms"])
        .output()
        .unwrap();
    assert_eq!(blocked.status.code(), Some(124), "{}", stderr(&blocked));

    fixture.signal("second.done");
    fixture.await_gate("second.returned", &mut outer);
    fixture.await_status(&mut outer, idle);
    let admitted = fixture
        .command()
        .current_dir(&other)
        .args(["check", "--admission-budget", SUCCESS_ADMISSION])
        .output()
        .unwrap();
    assert!(admitted.status.success(), "{}", stderr(&admitted));
    fixture.signal("outer.done");
    assert!(outer.finish().success());
    fixture.assert_idle_slots(5);
}

#[test]
fn a_crashed_nested_build_returns_its_borrow_while_exec_keeps_the_slot() {
    let fixture = Fixture::new();
    let other = fixture.install_blocking_cargo();
    let mut outer = fixture.spawn(
        fixture
            .command()
            .env("GATES", fixture.scratch.path())
            .args([
                "exec",
                "--execution-budget",
                OUTER_WINDOW,
                "--",
                "/bin/sh",
                "-ec",
                r#"
            if CRASH_BUILD=1 "$1" check; then exit 99; else
                test "$?" -eq 137
            fi
            touch "$GATES/crash.done"
            while [ ! -f "$GATES/outer.done" ]; do sleep 0.02; done
            "#,
                "outer",
            ])
            .arg(OXIDE.as_path()),
    );
    // The nested build has no admission bound: it can only wait for cold
    // setup and the host permit, and the outer window ends it otherwise.
    fixture.await_gate("crash.done", &mut outer);
    fixture.await_status(
        &mut outer,
        "held by exec /bin/sh (slot custody only; no host build permit)",
    );
    let admitted = fixture
        .command()
        .current_dir(&other)
        .args(["check", "--admission-budget", SUCCESS_ADMISSION])
        .output()
        .unwrap();
    assert!(admitted.status.success(), "{}", stderr(&admitted));
    fixture.signal("outer.done");
    assert!(outer.finish().success());
    fixture.assert_idle_slots(3);
}

/// A build admitted under an admission budget, whose budget ends during its
/// release wait, exits 124 with the admission message, releases its slot, and
/// leaves no queue entry. Gate files order every step: the test takes the
/// admission lock only once the wait has begun, and drops it only after the
/// budget has ended, so no clock decides the outcome.
#[test]
#[allow(unsafe_code, reason = "Calls libc flock")]
fn an_admission_budget_ending_during_a_release_wait_exits_124_and_releases() {
    let fixture = Fixture::new();
    let stderr_path = fixture.scratch.path().join("check.stderr");
    let stderr = fs::File::create(&stderr_path).unwrap();
    let mut check = fixture.spawn(
        fixture
            .command()
            .env("OXIDE_TEST_RELEASE_GATE", fixture.scratch.path())
            .stderr(std::process::Stdio::from(stderr))
            .args(["check", "--admission-budget", SUCCESS_ADMISSION]),
    );
    fixture.await_gate("release.entered", &mut check);
    // The admission lock is free: the command has not begun its release wait.
    let lock = fs::OpenOptions::new()
        .write(true)
        .open(
            fixture
                .pool
                .join(oxide_storage::lease::MANAGED_NAME)
                .join("admission.lock"),
        )
        .unwrap();
    // SAFETY: `lock` is a live descriptor owned by this test.
    assert_eq!(
        unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        0
    );
    fixture.signal("release.held");
    // The wait has tried the held lock and is waiting for it.
    fixture.await_gate("release.contended", &mut check);
    // End the budget while the lock is still held and the wait is active.
    fixture.signal("release.expire");
    // The wait has made a failed attempt after the budget ended, against the
    // held lock. Only now does the test release the lock, so the wait cannot
    // take a free lock without first seeing it held.
    fixture.await_gate("release.post-expiry", &mut check);
    drop(lock);

    let status = check.finish();
    let message = fs::read_to_string(&stderr_path).unwrap();
    assert_eq!(status.code(), Some(124), "{message}");
    assert!(
        message.contains("stopped by the admission budget"),
        "{message}"
    );
    fixture.assert_idle_slots(1);
}

/// A failed assertion drops its handles while a scenario is still waiting.
/// Teardown must release and reap the process before the fixture is removed.
#[test]
#[allow(unsafe_code, reason = "Calls libc kill")]
fn teardown_reaps_a_waiting_scenario_before_removing_its_fixture() {
    let fixture = Fixture::new();
    let pid = {
        let mut outer = fixture.spawn(fixture.command().env("GATES", fixture.scratch.path()).args(
            [
                "exec",
                "--execution-budget",
                OUTER_WINDOW,
                "--",
                "/bin/sh",
                "-ec",
                r#"
            touch "$GATES/outer.ready"
            while [ ! -f "$GATES/outer.done" ]; do sleep 0.02; done
            "#,
            ],
        ));
        fixture.await_gate("outer.ready", &mut outer);
        outer.id()
    };
    // The drop above returned only after the process was reaped, so no such
    // process remains.
    // SAFETY: signal 0 only probes the pid; it sends nothing.
    let probe = unsafe { libc::kill(pid as libc::pid_t, 0) };
    assert_eq!(probe, -1);
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ESRCH)
    );
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn nested_execs_take_spare_slots_at_a_host_limit_of_one() {
    let fixture = Fixture::new();
    let tool = fixture.scratch.path().join("nested.sh");
    fs::write(
        &tool,
        r#"
        printf '%s\n' "$CARGO_BUILD_BUILD_DIR" "$OXIDE_SESSION_BROKER"
        if [ "$2" -gt 0 ]; then
            "$1" exec -- /bin/sh -e "$0" "$1" "$(( $2 - 1 ))"
        fi
        "#,
    )
    .unwrap();
    let output = fixture
        .command()
        .args([
            "exec",
            "--execution-budget",
            OUTER_WINDOW,
            "--",
            "/bin/sh",
            "-e",
        ])
        .arg(tool)
        .arg(OXIDE.as_path())
        .arg("2")
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(
        !stderr(&output).contains("waiting for a build slot"),
        "{}",
        stderr(&output)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    let lines: Vec<_> = stdout.lines().collect();
    assert_eq!(lines.len(), 6, "{stdout}");
    let build_dirs = [lines[0], lines[2], lines[4]];
    assert!(build_dirs
        .iter()
        .all(|path| Path::new(path).starts_with(&fixture.pool)));
    assert_ne!(build_dirs[0], build_dirs[1]);
    assert_ne!(build_dirs[0], build_dirs[2]);
    assert_ne!(build_dirs[1], build_dirs[2]);
    // A broker socket sits under the scratch root exactly when its derived path
    // fits there. Otherwise the broker uses its private fallback.
    let fits = fixture
        .scratch
        .path()
        .join("ox.XXXXXX")
        .join("s")
        .as_os_str()
        .len()
        <= SOCKET_BOUND;
    for endpoint in [lines[1], lines[3], lines[5]] {
        let dir = Path::new(endpoint).parent().unwrap();
        assert!(
            dir.starts_with(fixture.scratch.path()) == fits && !dir.exists(),
            "{endpoint}"
        );
    }
    fixture.assert_idle_slots(3);
}

#[test]
fn a_joined_slot_leaves_the_other_host_permit_available() {
    let fixture = Fixture::new();
    let output = fixture
        .command()
        .env("OXIDE_MAX_ACTIVE", "2")
        .args([
            "exec",
            "--execution-budget",
            OUTER_WINDOW,
            "--",
            "/bin/sh",
            "-ec",
            r#"
        "$1" exec -- /bin/sh -ec '
            touch member-ready
            while [ ! -f member-done ]; do sleep 0.02; done
        ' &
        member=$!
        trap 'touch member-done; wait "$member"' EXIT
        while [ ! -f member-ready ]; do sleep 0.02; done
        env -u OXIDE_SESSION_BROKER -u OXIDE_SESSION_TOKEN \
            "$1" exec --admission-budget 60s -- /usr/bin/true
        "#,
            "outer",
        ])
        .arg(OXIDE.as_path())
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    fixture.assert_idle_slots(3);
}

/// A nested command spawned from a leased command whose temporary root is too
/// deep for the socket path runs and succeeds, and the outer command's
/// advertised endpoint sits outside that root, in the fallback directory. The
/// root is built here, so the test holds at any scratch depth. Success alone does
/// not prove the nested exec joined: an independent exec can also succeed, since
/// the outer exec yields its host permit. The join is proven by
/// `a_nested_command_that_joins_the_fallback_takes_the_outer_window`.
#[test]
fn a_nested_child_at_a_long_root_joins_the_outer_session_through_the_fallback() {
    let fixture = Fixture::new();
    let long = fixture.scratch.path().join("long-root-".repeat(12));
    fs::create_dir(&long).unwrap();
    let record = fixture.scratch.path().join("broker-endpoint");
    let output = fixture
        .command()
        .env("TMPDIR", &long)
        .env("TMP", &long)
        .env("TEMP", &long)
        .env("RECORD", &record)
        .args([
            "exec",
            "--execution-budget",
            OUTER_WINDOW,
            "--",
            "/bin/sh",
            "-ec",
            r#"
        printf '%s' "$OXIDE_SESSION_BROKER" > "$RECORD"
        "$1" exec --admission-budget 60s -- /usr/bin/true
        "#,
            "outer",
        ])
        .arg(OXIDE.as_path())
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(
        !stderr(&output).contains("cannot join"),
        "{}",
        stderr(&output)
    );
    let endpoint = PathBuf::from(fs::read_to_string(&record).unwrap());
    assert!(
        !endpoint.starts_with(&long),
        "the socket should sit outside the too-deep root: {}",
        endpoint.display()
    );
    assert_eq!(endpoint.file_name().unwrap(), "s");
    // The outer command and its joined nested command each held a slot.
    fixture.assert_idle_slots(2);
}

/// Wait for the outer command to record its advertised endpoint and token. It
/// writes them with an atomic rename, so a read sees both lines or neither.
fn await_endpoint(record: &Path, outer: &mut Running<'_>) -> (String, String) {
    loop {
        if let Ok(text) = fs::read_to_string(record) {
            let mut lines = text.lines();
            if let (Some(endpoint), Some(token)) = (lines.next(), lines.next()) {
                return (endpoint.to_owned(), token.to_owned());
            }
        }
        if let Some(status) = outer.exited() {
            panic!("the outer command ended ({status}) before it recorded the endpoint");
        }
        thread::sleep(POLL);
    }
}

/// Run one nested `exec` directly, with a 90 s execution budget and its budget
/// events on a pipe. A session, when given, is advertised through the
/// environment. Returns the output and the events the command wrote.
fn nested_run(fixture: &Fixture, session: Option<(&str, &str)>) -> (Output, Vec<Value>) {
    let (reader, writer) = std::io::pipe().unwrap();
    let output = {
        let mut command = fixture.command();
        if let Some((endpoint, token)) = session {
            command
                .env("OXIDE_SESSION_BROKER", endpoint)
                .env("OXIDE_SESSION_TOKEN", token);
        }
        command.args([
            "exec",
            "--admission-budget",
            "90s",
            "--execution-budget",
            "90s",
        ]);
        pass_budget_event_pipe(&mut command, writer);
        command
            .args(["--", "/bin/sh", "-c", "exit 0"])
            .output()
            .unwrap()
    };
    let events = BufReader::new(reader)
        .lines()
        .map(|line| serde_json::from_str(&line.unwrap()).unwrap())
        .collect();
    (output, events)
}

/// The execution window the admitted child reported, in milliseconds.
fn reported_window(output: &Output, events: &[Value]) -> u64 {
    let [started, _] = events else {
        panic!(
            "expected start and finish records: {events:?}\n{}",
            stderr(output)
        );
    };
    assert_eq!(started["event"], "admitted_child_started");
    started["execution_ms"].as_u64().unwrap()
}

/// A nested command that joins the outer session through the fallback endpoint
/// takes its execution window from the outer deadline, so it reports at most the
/// outer window. The same command run without the session reports its own 90 s.
/// A wrong token is refused. The outer command runs at a root too deep for the
/// socket, and the test holds it open until it is released.
#[test]
fn a_nested_command_that_joins_the_fallback_takes_the_outer_window() {
    const OUTER_MS: u64 = 60_000;
    const OWN_MS: u64 = 90_000;
    let fixture = Fixture::new();
    let long = fixture.scratch.path().join("long-root-".repeat(12));
    fs::create_dir(&long).unwrap();
    let record = fixture.scratch.path().join("endpoint");
    let release = fixture.scratch.path().join("release");
    let mut outer = fixture.spawn(
        fixture
            .command()
            .env("TMPDIR", &long)
            .env("TMP", &long)
            .env("TEMP", &long)
            .env("RECORD", &record)
            .env("RELEASE", &release)
            .args([
                "exec",
                "--execution-budget",
                "60s",
                "--",
                "/bin/sh",
                "-ec",
                r#"
            printf '%s\n%s\n' "$OXIDE_SESSION_BROKER" "$OXIDE_SESSION_TOKEN" > "$RECORD.tmp"
            mv "$RECORD.tmp" "$RECORD"
            while [ ! -f "$RELEASE" ]; do sleep 0.02; done
            "#,
                "outer",
            ])
            .arg(OXIDE.as_path()),
    );
    let (endpoint, token) = await_endpoint(&record, &mut outer);
    assert!(!Path::new(&endpoint).starts_with(&long));

    let (output, events) = nested_run(&fixture, Some((&endpoint, &token)));
    assert!(output.status.success(), "{}", stderr(&output));
    let joined = reported_window(&output, &events);
    assert!(
        (1..=OUTER_MS).contains(&joined),
        "a joined command reports the outer window, got {joined} ms"
    );

    let (output, _) = nested_run(&fixture, Some((&endpoint, &"f".repeat(64))));
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("cannot join the outer Oxide session"),
        "{}",
        stderr(&output)
    );

    let (output, events) = nested_run(&fixture, None);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(reported_window(&output, &events), OWN_MS);

    fs::write(&release, "").unwrap();
    assert!(outer.finish().success());
}

/// The longest socket path the platform accepts, without the terminating NUL.
const SOCKET_BOUND: usize = if cfg!(target_os = "macos") { 103 } else { 107 };

/// Write one gate decision to the stderr of the test run. Libtest captures the
/// test's own `eprint!` output and shows it only on failure. A child process
/// inherits the real stderr instead, so the decision reaches the log of every
/// run, passing or not.
fn report_gate(test: &str, decision: &str) {
    let _ = Command::new("/bin/sh")
        .arg("-c")
        .arg("printf '%s\\n' \"$1\" >&2")
        .arg("gate")
        .arg(format!("{test}: {decision}"))
        .status();
}

/// Gate for the fake-broker tests. Their socket must sit under the task scratch
/// root, because fixtures stay under the task TMPDIR. Each call reports whether
/// the full body runs or is skipped, with the path length and the limit. Returns
/// `true` when the caller must return early.
fn fake_broker_socket_too_long(test: &str, scratch: &Path) -> bool {
    let length = scratch.join("broker").join("s").as_os_str().len();
    if length <= SOCKET_BOUND {
        report_gate(
            test,
            &format!("runs; fake broker socket {length} bytes, limit {SOCKET_BOUND}"),
        );
        return false;
    }
    report_gate(
        test,
        &format!("skipped; fake broker socket {length} bytes, over the {SOCKET_BOUND}-byte limit"),
    );
    true
}

/// Supply a fixed remaining window without a competing outer signal. The
/// conversation also proves the process releases on the original connection.
fn with_broker(
    fixture: &Fixture,
    remaining_ms: u64,
    run: impl FnOnce(&mut Command) -> Output,
) -> Output {
    let dir = fixture.scratch.path().join("broker");
    fs::create_dir(&dir).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    let path = dir.join("s");
    let listener = UnixListener::bind(&path).unwrap();
    listener.set_nonblocking(true).unwrap();
    let server = thread::spawn(move || {
        let start = std::time::Instant::now();
        let stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(error)
                    if error.kind() == std::io::ErrorKind::WouldBlock
                        && start.elapsed() < Duration::from_secs(5) =>
                {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("broker accept: {error}"),
            }
        };
        // Darwin accepted sockets inherit the listener's nonblocking mode.
        stream.set_nonblocking(false).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(90)))
            .unwrap();
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let join: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(join["body"]["type"], "join");
        assert_eq!(join["body"]["token"].as_str(), Some(TOKEN));
        writeln!(
            reader.get_mut(),
            "{{\"version\":1,\"body\":{{\"type\":\"joined\",\"session_id\":\"test\",\"member_id\":1,\"permit_mode\":\"inherited\",\"remaining_execution_ms\":{remaining_ms}}}}}"
        ).unwrap();
        line.clear();
        reader.read_line(&mut line).unwrap();
        let release: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(release["body"]["type"], "release");
        assert_eq!(release["body"]["member_id"], 1);
        writeln!(
            reader.get_mut(),
            r#"{{"version":1,"body":{{"type":"released"}}}}"#
        )
        .unwrap();
    });
    let output = run(fixture
        .command()
        .env("OXIDE_SESSION_BROKER", &path)
        .env("OXIDE_SESSION_TOKEN", TOKEN));
    server.join().unwrap();
    fs::remove_file(path).unwrap();
    fs::remove_dir(dir).unwrap();
    output
}

#[test]
fn exhausted_outer_window_refuses_before_opening_a_pool() {
    let fixture = Fixture::new();
    if fake_broker_socket_too_long(
        "exhausted_outer_window_refuses_before_opening_a_pool",
        fixture.scratch.path(),
    ) {
        return;
    }
    let output = with_broker(&fixture, 0, |command| {
        command
            .args(["exec", "--admission-budget", "30s", "--", "/usr/bin/true"])
            .output()
            .unwrap()
    });
    assert_eq!(output.status.code(), Some(124), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("stopped by the admission budget"),
        "{}",
        stderr(&output)
    );
    assert!(!fixture.pool.exists());
    assert!(!fixture.scratch.path().join("cargo.log").exists());
}

#[allow(unsafe_code, reason = "Calls libc fcntl")]
fn pass_budget_event_pipe(command: &mut Command, writer: std::io::PipeWriter) {
    let fd = writer.as_raw_fd();
    // SAFETY: the pipe is new and writer owns the open descriptor.
    assert_eq!(
        unsafe { libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK) },
        0
    );
    command.arg("--budget-events").arg(fd.to_string());
    // SAFETY: the closure keeps the descriptor open and uses only fcntl and
    // errno in the child. Clearing CLOEXEC here affects only this child.
    unsafe {
        command.pre_exec(move || {
            if libc::fcntl(writer.as_raw_fd(), libc::F_SETFD, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

#[test]
fn execution_budget_uses_the_tighter_window() {
    const OUTER_MS: u64 = 60_000;
    let fixture = Fixture::new();
    if fake_broker_socket_too_long(
        "execution_budget_uses_the_tighter_window",
        fixture.scratch.path(),
    ) {
        return;
    }
    // First-use pool creation and its Time Machine exclusion belong to setup.
    let setup = fixture
        .command()
        .args(["exec", "--", "/bin/sh", "-c", ":"])
        .output()
        .unwrap();
    assert!(setup.status.success(), "{}", stderr(&setup));

    for (inner_budget, tool, code, outcome) in [
        ("90s", "echo tool-started", 0, "child_exit"),
        (
            "2s",
            "echo tool-started; exec /bin/sleep 20",
            125,
            "execution_deadline",
        ),
    ] {
        let (reader, writer) = std::io::pipe().unwrap();
        let output = with_broker(&fixture, OUTER_MS, |command| {
            command.args([
                "exec",
                "--admission-budget",
                "90s",
                "--execution-budget",
                inner_budget,
            ]);
            pass_budget_event_pipe(command, writer);
            command
                .args(["--", "/bin/sh", "-c", tool])
                .output()
                .unwrap()
        });
        let error = stderr(&output);
        assert_eq!(output.status.code(), Some(code), "{error}");
        assert_eq!(output.stdout, b"tool-started\n");
        let events: Vec<Value> = BufReader::new(reader)
            .lines()
            .map(|line| serde_json::from_str(&line.unwrap()).unwrap())
            .collect();
        let [started, finished] = events.as_slice() else {
            panic!("expected start and finish records: {events:?}\n{error}");
        };
        assert_eq!(started["event"], "admitted_child_started");
        assert_eq!(started["spawn_late"], false);
        let admission = started["admission_ms"].as_u64().unwrap();
        // Admission is reported from command start, which precedes Join.
        assert!((1..90_000).contains(&admission), "{started}");
        let execution = started["execution_ms"].as_u64().unwrap();
        if code == 0 {
            assert!((1..=OUTER_MS).contains(&execution), "{started}");
            assert!(
                execution < admission,
                "admission consumes the outer window: {started}"
            );
        } else {
            assert_eq!(execution, 2000, "{started}");
        }
        assert_eq!(finished["event"], "finished");
        assert_eq!(finished["outcome"], outcome);
        assert_eq!(finished["exit_code"], code);
        fixture.assert_idle_slots(1);
        assert!(
            fs::read_dir(fixture.scratch.path()).unwrap().all(|entry| {
                !entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with("ox.")
            }),
            "the leased child's broker directory survived timeout"
        );
    }
}

#[test]
fn unreachable_broker_refuses_leases_and_leaves_nonjoining_commands_alone() {
    let fixture = Fixture::new();
    let mut command = fixture.command();
    command
        .env(
            "OXIDE_SESSION_BROKER",
            fixture.scratch.path().join("missing"),
        )
        .env("OXIDE_SESSION_TOKEN", TOKEN);
    let output = command
        .args(["exec", "--", "/usr/bin/true"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("cannot join the outer Oxide session"),
        "{}",
        stderr(&output)
    );

    for args in [
        &["--help"][..],
        &["exec", "--help"],
        &["fmt"],
        &["deny"],
        &["status"],
        &["pool", "describe", "--json"],
        &["outputs", "plan"],
    ] {
        let output = fixture
            .command()
            .env(
                "OXIDE_SESSION_BROKER",
                fixture.scratch.path().join("missing"),
            )
            .env("OXIDE_SESSION_TOKEN", TOKEN)
            .args(args)
            .output()
            .unwrap();
        assert!(
            !stderr(&output).contains("session"),
            "{args:?}: {}",
            stderr(&output)
        );
    }
    assert!(!fixture.pool.exists());
}

#[allow(
    unsafe_code,
    reason = "Creates a nonblocking Unix socket and small backlog listener for saturation tests"
)]
fn try_nonblocking_connect(path: &Path) -> std::io::Result<UnixStream> {
    let bytes = path.as_os_str().as_bytes();
    // SAFETY: zero-initialized sockaddr_un is valid before writing sun_family and sun_path.
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    address.sun_family = libc::sa_family_t::try_from(libc::AF_UNIX).expect("AF_UNIX fits");
    assert!(bytes.len() < address.sun_path.len());
    // SAFETY: `bytes.len() < address.sun_path.len()` and `sun_path` is zeroed.
    unsafe {
        std::ptr::copy_nonoverlapping(
            bytes.as_ptr(),
            address.sun_path.as_mut_ptr().cast::<u8>(),
            bytes.len(),
        );
    }
    let address_len = std::mem::offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1;
    let address_len = libc::socklen_t::try_from(address_len).expect("socklen_t fits");
    #[cfg(target_os = "macos")]
    {
        address.sun_len = u8::try_from(address_len).expect("sun_len fits");
    }
    // SAFETY: AF_UNIX, SOCK_STREAM, 0 are valid socket arguments.
    let raw_fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
    if raw_fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `raw_fd` is newly created and owned here.
    let owned = unsafe { OwnedFd::from_raw_fd(raw_fd) };
    let stream = UnixStream::from(owned);
    stream.set_nonblocking(true)?;
    // SAFETY: `address` is initialized for `address_len` bytes.
    let status =
        unsafe { libc::connect(stream.as_raw_fd(), (&raw const address).cast(), address_len) };
    if status != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(stream)
}

#[allow(
    unsafe_code,
    reason = "Sets a small test listen backlog and optional liveness lock"
)]
fn bind_saturated_broker(
    dir: &Path,
    with_live_lock: bool,
) -> (PathBuf, UnixListener, Option<fs::File>, Vec<UnixStream>) {
    use std::os::unix::fs::OpenOptionsExt;

    fs::create_dir(dir).unwrap();
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
    let live_lock = if with_live_lock {
        let lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(dir.join("live"))
            .unwrap();
        // SAFETY: `lock` is an open descriptor owned here; LOCK_EX | LOCK_NB is valid.
        assert_eq!(
            unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0
        );
        Some(lock)
    } else {
        None
    };
    let path = dir.join("s");
    let listener = UnixListener::bind(&path).unwrap();
    // SAFETY: `listener` is bound and `1` is a valid listen backlog.
    assert_eq!(unsafe { libc::listen(listener.as_raw_fd(), 1) }, 0);
    listener.set_nonblocking(true).unwrap();

    let mut held = Vec::new();
    for _ in 0..64 {
        match try_nonblocking_connect(&path) {
            Ok(stream) => held.push(stream),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::ConnectionRefused
                ) =>
            {
                assert!(!held.is_empty());
                return (path, listener, live_lock, held);
            }
            Err(error) => panic!("unexpected connect error while saturating backlog: {error}"),
        }
    }
    panic!("listener with backlog=1 did not saturate");
}

fn run_saturated_broker_retry_case(test_name: &str, with_live_lock: bool) {
    let fixture = Fixture::new();
    if fake_broker_socket_too_long(test_name, fixture.scratch.path()) {
        return;
    }
    let dir = fixture.scratch.path().join("broker");
    let (path, listener, live_lock, held) = bind_saturated_broker(&dir, with_live_lock);
    let queued = held.len();
    let server = thread::spawn(move || {
        let _keep_live = live_lock;
        thread::sleep(Duration::from_millis(80));
        drop(held);
        for _ in 0..queued {
            let (stream, _) = listener.accept().unwrap();
            drop(stream);
        }
        let start = Instant::now();
        let stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(error)
                    if error.kind() == std::io::ErrorKind::WouldBlock
                        && start.elapsed() < Duration::from_secs(10) =>
                {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("broker accept: {error}"),
            }
        };
        stream.set_nonblocking(false).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(90)))
            .unwrap();
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let join: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(join["body"]["type"], "join");
        assert_eq!(join["body"]["token"].as_str(), Some(TOKEN));
        writeln!(
            reader.get_mut(),
            "{{\"version\":1,\"body\":{{\"type\":\"joined\",\"session_id\":\"test\",\"member_id\":1,\"permit_mode\":\"inherited\",\"remaining_execution_ms\":60000}}}}"
        )
        .unwrap();
        line.clear();
        reader.read_line(&mut line).unwrap();
        let release: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(release["body"]["type"], "release");
        writeln!(
            reader.get_mut(),
            r#"{{"version":1,"body":{{"type":"released"}}}}"#
        )
        .unwrap();
    });

    let output = fixture
        .command()
        .env("OXIDE_SESSION_BROKER", &path)
        .env("OXIDE_SESSION_TOKEN", TOKEN)
        .args([
            "exec",
            "--admission-budget",
            SUCCESS_ADMISSION,
            "--",
            "/usr/bin/true",
        ])
        .output()
        .unwrap();
    server.join().unwrap();
    fs::remove_file(path).unwrap();
    if with_live_lock {
        fs::remove_file(dir.join("live")).unwrap();
    }
    fs::remove_dir(dir).unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
}

#[test]
fn nested_join_retries_saturated_broker_and_succeeds() {
    run_saturated_broker_retry_case("nested_join_retries_saturated_broker_and_succeeds", true);
}

#[test]
fn nested_join_retries_saturated_old_style_broker_without_live_lock() {
    run_saturated_broker_retry_case(
        "nested_join_retries_saturated_old_style_broker_without_live_lock",
        false,
    );
}

#[test]
fn nested_join_fails_with_clear_message_when_broker_stays_saturated() {
    let fixture = Fixture::new();
    if fake_broker_socket_too_long(
        "nested_join_fails_with_clear_message_when_broker_stays_saturated",
        fixture.scratch.path(),
    ) {
        return;
    }
    let dir = fixture.scratch.path().join("broker");
    let (path, listener, live_lock, held) = bind_saturated_broker(&dir, true);
    let output = fixture
        .command()
        .env("OXIDE_SESSION_BROKER", &path)
        .env("OXIDE_SESSION_TOKEN", TOKEN)
        .args(["exec", "--admission-budget", "150ms", "--", "/usr/bin/true"])
        .output()
        .unwrap();
    drop(held);
    drop(listener);
    drop(live_lock);
    fs::remove_file(path).unwrap();
    fs::remove_file(dir.join("live")).unwrap();
    fs::remove_dir(dir).unwrap();
    assert!(!output.status.success());
    let message = stderr(&output);
    assert!(
        message.contains("cannot join the outer Oxide session"),
        "{message}"
    );
    assert!(
        message.contains("the outer session's broker was saturated"),
        "{message}"
    );
    assert!(!fixture.pool.exists());
}

#[test]
fn nested_join_fails_immediately_on_stale_broker_socket() {
    let fixture = Fixture::new();
    if fake_broker_socket_too_long(
        "nested_join_fails_immediately_on_stale_broker_socket",
        fixture.scratch.path(),
    ) {
        return;
    }
    let dir = fixture.scratch.path().join("broker");
    fs::create_dir(&dir).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    let path = dir.join("s");
    let listener = UnixListener::bind(&path).unwrap();
    fs::write(dir.join("live"), "").unwrap();
    drop(listener);

    let output = fixture
        .command()
        .env("OXIDE_SESSION_BROKER", &path)
        .env("OXIDE_SESSION_TOKEN", TOKEN)
        .args([
            "exec",
            "--admission-budget",
            SUCCESS_ADMISSION,
            "--",
            "/usr/bin/true",
        ])
        .output()
        .unwrap();
    fs::remove_file(path).unwrap();
    fs::remove_file(dir.join("live")).unwrap();
    fs::remove_dir(dir).unwrap();
    assert!(!output.status.success());
    let message = stderr(&output);
    assert!(
        message.contains("cannot join the outer Oxide session"),
        "{message}"
    );
    assert!(!message.contains("saturated"), "{message}");
    assert!(!fixture.pool.exists());
}
