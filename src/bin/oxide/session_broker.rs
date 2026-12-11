//! Parent-owned transport for nested session membership and permit borrowing.

#[cfg(any(target_os = "macos", target_os = "linux"))]
mod socket_root;
#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod tests;
mod wire;

use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::ffi::{CString, OsStr};
use std::fs::{self, File, Permissions};
use std::io::{self, BufRead, BufReader, Read};
use std::net::Shutdown;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError},
    Arc,
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use wire::{Request, Response};

pub(super) const BROKER_ENV: &str = "OXIDE_SESSION_BROKER";
pub(super) const TOKEN_ENV: &str = "OXIDE_SESSION_TOKEN";
const SOCKET_NAME: &str = "s";
const LIVE_LOCK_NAME: &str = "live";
/// `sun_path` is the last field, so its capacity is the struct tail. That is
/// 104 bytes on Darwin and 108 on Linux, both including the terminator.
const SUN_PATH_BYTES: usize =
    std::mem::size_of::<libc::sockaddr_un>() - std::mem::offset_of!(libc::sockaddr_un, sun_path);
const MAX_SOCKET_PATH_BYTES: usize = SUN_PATH_BYTES - 1;
/// Platforms with the peer-credential check and the broker's Unix-socket
/// transport. Other Unix targets refuse before binding or joining.
pub(super) const SUPPORTED: bool = cfg!(any(target_os = "macos", target_os = "linux"));
const MAX_CONNECTIONS: usize = 64;
const ACCEPT_INTERVAL: Duration = Duration::from_millis(10);
const AUTH_READ_TIMEOUT: Duration = Duration::from_secs(2);
/// Upper bound for retrying a saturated broker socket when no tighter command
/// deadline applies.
const CONNECT_RETRY_TIMEOUT: Duration = Duration::from_secs(2);
const CONNECT_INITIAL_BACKOFF: Duration = Duration::from_millis(5);
const CONNECT_MAX_BACKOFF: Duration = Duration::from_millis(50);
const TOKEN_HEX_BYTES: usize = 64;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum PermitMode {
    Inherited,
    BorrowRequired,
}

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Joined {
    pub session_id: String,
    pub member_id: u64,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub remaining_execution_ms: Option<u64>,
    pub permit_mode: PermitMode,
}

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PermitGranted {
    pub borrow_id: u64,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub remaining_execution_ms: Option<u64>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum PermitDenial {
    Unavailable,
    Busy,
    DeadlineExpired,
}

/// A grant owns its share of the permit until the connection ends.
pub(super) type PermitGrant = Box<dyn Send>;

/// The broker calls this concurrently. A pending borrow must observe the
/// deadline and the connection, which is also how broker shutdown cancels it.
pub(super) trait PermitController: Send + Sync + 'static {
    fn borrow(&self, id: u64, wait: &BorrowWait<'_>) -> Result<PermitGrant, PermitDenial>;
}

pub(super) struct DenyBorrowing;

impl PermitController for DenyBorrowing {
    fn borrow(&self, _: u64, _: &BorrowWait<'_>) -> Result<PermitGrant, PermitDenial> {
        Err(PermitDenial::Unavailable)
    }
}

const BORROW_POLL: Duration = Duration::from_millis(50);

pub(super) struct BorrowWait<'a> {
    peer: &'a UnixStream,
    deadline: Option<Instant>,
}

impl BorrowWait<'_> {
    #[cfg(test)]
    pub(super) fn for_tests(peer: &UnixStream) -> BorrowWait<'_> {
        BorrowWait {
            peer,
            deadline: None,
        }
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        self.deadline
    }

    pub(super) fn check(&self) -> Result<(), PermitDenial> {
        self.check_after(Duration::ZERO)
    }

    pub(super) fn wait(&self) -> Result<(), PermitDenial> {
        self.check_after(BORROW_POLL)
    }

    fn check_after(&self, limit: Duration) -> Result<(), PermitDenial> {
        if socket_ready(self.peer, time_left(self.deadline, limit))
            .map_err(|_| PermitDenial::Unavailable)?
        {
            return Err(PermitDenial::Unavailable);
        }
        if remaining_ms(self.deadline) == Some(0) {
            return Err(PermitDenial::DeadlineExpired);
        }
        Ok(())
    }
}

fn time_left(deadline: Option<Instant>, limit: Duration) -> Duration {
    deadline.map_or(limit, |at| {
        limit.min(at.saturating_duration_since(Instant::now()))
    })
}

#[allow(unsafe_code, reason = "Calls libc poll")]
fn socket_ready(socket: &UnixStream, limit: Duration) -> io::Result<bool> {
    let mut poll = libc::pollfd {
        fd: socket.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    let timeout = i32::try_from(limit.as_millis()).unwrap_or(i32::MAX);
    // SAFETY: one valid pollfd and a bounded, nonnegative timeout.
    let ready = unsafe { libc::poll(&raw mut poll, 1, timeout) };
    if ready < 0 {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
    Ok(ready > 0)
}

struct SocketDirectory {
    path: PathBuf,
}

impl SocketDirectory {
    /// Use the caller's root when trusted and short enough, or try fallback bases.
    fn create(root: &Path, fallbacks: &[PathBuf]) -> io::Result<Self> {
        let root = root.canonicalize()?;
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        if let Err(error) = socket_root::verify(&root) {
            return Self::fallback(fallbacks, &error.to_string());
        }
        if socket_fits(&root, DEFAULT_PREFIX) {
            return Self::make(&root, DEFAULT_PREFIX);
        }
        let derived = root
            .join(format!("{DEFAULT_PREFIX}XXXXXX"))
            .join(SOCKET_NAME);
        let reason = format!(
            "session broker cannot bind {} ({} bytes, over the {MAX_SOCKET_PATH_BYTES}-byte limit)",
            derived.display(),
            derived.as_os_str().len()
        );
        Self::fallback(fallbacks, &reason)
    }

    /// The first base that yields a verified private directory whose socket
    /// fits. A refusal names the root reason and every base it tried.
    fn fallback(bases: &[PathBuf], reason: &str) -> io::Result<Self> {
        let mut refusals = Vec::new();
        for base in bases {
            match Self::in_fallback(base) {
                Ok(directory) => return Ok(directory),
                Err(error) => refusals.push(format!("{}: {error}", base.display())),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{reason} and no fallback is safe: {}", refusals.join("; ")),
        ))
    }

    /// One fallback base. A link at the base itself is refused. The canonical
    /// base gets the same ancestor checks as the root.
    fn in_fallback(base: &Path) -> io::Result<Self> {
        if fs::symlink_metadata(base)?.file_type().is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "is a symbolic link",
            ));
        }
        let base = base.canonicalize()?;
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        socket_root::verify(&base)?;
        let prefix = fallback_prefix();
        if !socket_fits(&base, &prefix) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "its socket path would be too long",
            ));
        }
        Self::make(&base, &prefix)
    }

    /// A fresh `0700` directory named `prefix` plus six random characters.
    /// The caller checks that the socket path fits before it gets here.
    #[allow(unsafe_code, reason = "Creates a private directory using libc mkdtemp")]
    fn make(parent: &Path, prefix: &str) -> io::Result<Self> {
        let template = parent.join(format!("{prefix}XXXXXX"));
        let mut name = CString::new(template.as_os_str().as_bytes())
            .map_err(|_| wire::invalid("session broker directory contains NUL"))?
            .into_bytes_with_nul();
        // SAFETY: The writable, NUL-terminated template ends in six X bytes.
        if unsafe { libc::mkdtemp(name.as_mut_ptr().cast()) }.is_null() {
            return Err(io::Error::last_os_error());
        }
        name.pop(); // mkdtemp replaces the suffix in place and preserves the terminator.
        let directory = Self {
            path: OsStr::from_bytes(&name).into(),
        };
        fs::set_permissions(&directory.path, Permissions::from_mode(0o700))?;
        // Checked after the directory exists, so a default ACL inherited from
        // the parent is seen. Dropping `directory` on refusal removes it.
        #[cfg(target_os = "linux")]
        socket_root::verify_private_leaf(&directory.path)?;
        Ok(directory)
    }

    fn socket(&self) -> PathBuf {
        self.path.join(SOCKET_NAME)
    }

    fn live_lock(&self) -> PathBuf {
        self.path.join(LIVE_LOCK_NAME)
    }
}

/// Name prefix for the default directory inside the caller's root.
const DEFAULT_PREFIX: &str = "ox.";

/// Whether the socket under `parent/<prefix>XXXXXX` is within the bound.
fn socket_fits(parent: &Path, prefix: &str) -> bool {
    check_socket_path(&parent.join(format!("{prefix}XXXXXX")).join(SOCKET_NAME)).is_ok()
}

/// Name prefix for a fallback directory: `oxide-<uid>-`, so it is per user.
fn fallback_prefix() -> String {
    format!("oxide-{}-", crate::process::effective_uid())
}

/// Places a socket directory may go when the caller's root is untrusted or
/// makes the socket path too long, tried in order. `/tmp` is a link on macOS, and links are
/// refused, so macOS names its real directory.
#[cfg(target_os = "macos")]
fn fallback_bases() -> Vec<PathBuf> {
    vec![PathBuf::from("/private/tmp")]
}

#[cfg(target_os = "linux")]
fn fallback_bases() -> Vec<PathBuf> {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .into_iter()
        .chain([PathBuf::from("/tmp")])
        .collect()
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn fallback_bases() -> Vec<PathBuf> {
    Vec::new()
}

impl Drop for SocketDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_file(self.socket());
        let _ = fs::remove_file(self.live_lock());
        let _ = fs::remove_dir(&self.path);
    }
}

fn check_socket_path(path: &Path) -> io::Result<()> {
    let bytes = path.as_os_str().as_bytes();
    if !path.is_absolute() || bytes.len() > MAX_SOCKET_PATH_BYTES || bytes.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "session broker requires an absolute socket path of at most {MAX_SOCKET_PATH_BYTES} bytes without NUL"
            ),
        ));
    }
    Ok(())
}

fn random_hex<const N: usize>() -> io::Result<String> {
    let mut bytes = [0u8; N];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(oxide_storage::lower_hex(&bytes))
}

/// The kernel's effective UID of the connected peer, read through the socket.
#[cfg(target_os = "macos")]
#[allow(unsafe_code, reason = "Calls libc getpeereid")]
fn peer_uid(stream: &UnixStream) -> io::Result<libc::uid_t> {
    let mut uid = 0;
    let mut gid = 0;
    // SAFETY: The socket is open, and both output pointers are valid.
    if unsafe { libc::getpeereid(stream.as_raw_fd(), &raw mut uid, &raw mut gid) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(uid)
}

#[cfg(target_os = "linux")]
#[allow(unsafe_code, reason = "Calls libc getsockopt")]
fn peer_uid(stream: &UnixStream) -> io::Result<libc::uid_t> {
    let mut credentials = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut length = libc::socklen_t::try_from(std::mem::size_of::<libc::ucred>())
        .expect("ucred fits in socklen_t");
    // SAFETY: The socket is open. `credentials` and `length` are valid for the
    // size the kernel is told, and SO_PEERCRED writes one `ucred` into them.
    let status = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut credentials).cast(),
            &raw mut length,
        )
    };
    if status != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(credentials.uid)
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn check_peer(stream: &UnixStream) -> io::Result<()> {
    let uid = peer_uid(stream)?;

    if uid != crate::process::effective_uid() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "session broker peer has a different effective UID",
        ));
    }
    Ok(())
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn check_peer(_: &UnixStream) -> io::Result<()> {
    Err(unsupported())
}

/// Compare fixed-length tokens without an early exit on the first mismatch.
/// Token length is public: every token is exactly `TOKEN_HEX_BYTES` digits.
fn tokens_match(expected: &str, provided: &str) -> bool {
    if expected.len() != TOKEN_HEX_BYTES || provided.len() != TOKEN_HEX_BYTES {
        return false;
    }
    expected
        .bytes()
        .zip(provided.bytes())
        .fold(0u8, |difference, (left, right)| difference | (left ^ right))
        == 0
}

fn unsupported() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "session broker peer credentials are only supported on macOS and Linux",
    )
}

struct Session {
    id: String,
    token: String,
    permit_mode: PermitMode,
    members: AtomicUsize,
    permits: Box<dyn PermitController>,
}

#[cfg(test)]
#[allow(unsafe_code, reason = "Sets a small test listen backlog")]
fn set_listen_backlog(listener: &UnixListener, backlog: libc::c_int) -> io::Result<()> {
    // SAFETY: `listener` is a bound socket descriptor and `backlog` is a valid positive limit.
    if unsafe { libc::listen(listener.as_raw_fd(), backlog) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[allow(unsafe_code, reason = "Calls libc flock to advertise broker liveness")]
fn open_live_lock(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;

    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
        .open(path)?;
    // SAFETY: `file` is an open descriptor owned here; LOCK_EX | LOCK_NB is valid.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(file)
}

#[cfg(target_os = "macos")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum BrokerLiveness {
    Live,
    Closed,
    Unknown,
}

#[cfg(target_os = "macos")]
#[allow(
    unsafe_code,
    reason = "Probes the broker liveness flock on ECONNREFUSED"
)]
fn broker_liveness(socket_path: &Path) -> BrokerLiveness {
    use std::os::unix::fs::OpenOptionsExt;

    let Some(directory) = socket_path.parent() else {
        return BrokerLiveness::Closed;
    };
    let file = match fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
        .open(directory.join(LIVE_LOCK_NAME))
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return BrokerLiveness::Unknown,
        Err(_) => return BrokerLiveness::Closed,
    };
    loop {
        // SAFETY: `file` is an open descriptor owned here; LOCK_EX | LOCK_NB is valid.
        // While the broker holds LOCK_EX on its open file description, probing
        // returns WouldBlock; once the broker closes or dies, the probe succeeds
        // and drops immediately.
        let status = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if status == 0 {
            return BrokerLiveness::Closed;
        }
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return if error.kind() == io::ErrorKind::WouldBlock {
            BrokerLiveness::Live
        } else {
            BrokerLiveness::Closed
        };
    }
}

/// Bound before launch and armed once the outer execution start is observed.
pub(super) struct SessionBroker {
    directory: SocketDirectory,
    session: Arc<Session>,
    control: Option<Sender<Option<Instant>>>,
    accept_thread: Option<JoinHandle<()>>,
    armed: bool,
}

impl SessionBroker {
    /// Bind before spawning a leased child. Unsupported Unix targets get none.
    pub(super) fn for_child(root: &Path, command: &mut Command) -> Result<Option<Self>, String> {
        if !SUPPORTED {
            return Ok(None);
        }
        Self::for_permits(root, command, PermitMode::Inherited, DenyBorrowing).map(Some)
    }

    pub(super) fn for_permits(
        root: &Path,
        command: &mut Command,
        mode: PermitMode,
        permits: impl PermitController,
    ) -> Result<Self, String> {
        let broker = Self::bind(root, mode, permits)
            .map_err(|error| format!("cannot start the Oxide session broker: {error}"))?;
        broker.apply(command);
        Ok(broker)
    }

    /// Bind inside a caller-selected temporary directory with trusted ancestors,
    /// or in a private fallback when the root is untrusted or the path is too long.
    pub(super) fn bind(
        root: &Path,
        permit_mode: PermitMode,
        permits: impl PermitController,
    ) -> io::Result<Self> {
        Self::bind_with(root, &fallback_bases(), permit_mode, permits)
    }

    /// [`Self::bind`] with the fallback bases named, so a test can aim them at a fixture.
    fn bind_with(
        root: &Path,
        fallbacks: &[PathBuf],
        permit_mode: PermitMode,
        permits: impl PermitController,
    ) -> io::Result<Self> {
        Self::bind_with_backlog(root, fallbacks, None, permit_mode, permits)
    }

    fn bind_with_backlog(
        root: &Path,
        fallbacks: &[PathBuf],
        #[cfg_attr(not(test), allow(unused_variables))] backlog: Option<libc::c_int>,
        permit_mode: PermitMode,
        permits: impl PermitController,
    ) -> io::Result<Self> {
        if !SUPPORTED {
            return Err(unsupported());
        }
        let directory = SocketDirectory::create(root, fallbacks)?;
        let live_lock = open_live_lock(&directory.live_lock())?;
        // std binds with a 128-entry listen backlog, which matches macOS's default
        // kern.ipc.somaxconn (128) and exceeds MAX_CONNECTIONS (64); the
        // non-blocking accept loop drains it until WouldBlock on each wake-up.
        let listener = UnixListener::bind(directory.socket())?;
        #[cfg(test)]
        if let Some(backlog) = backlog {
            set_listen_backlog(&listener, backlog)?;
        }
        listener.set_nonblocking(true)?;
        let session = Arc::new(Session {
            id: random_hex::<16>()?,
            token: random_hex::<32>()?,
            permit_mode,
            members: AtomicUsize::new(0),
            permits: Box::new(permits),
        });
        let (control, commands) = mpsc::channel();
        let server_session = Arc::clone(&session);
        let accept_thread = thread::Builder::new()
            .name("oxide-session".into())
            .spawn(move || accept_connections(listener, live_lock, commands, server_session))?;
        Ok(Self {
            directory,
            session,
            control: Some(control),
            accept_thread: Some(accept_thread),
            armed: false,
        })
    }

    /// Advertise the endpoint privately to a command and its descendants.
    pub(super) fn apply(&self, command: &mut Command) {
        command
            .env(BROKER_ENV, self.directory.socket())
            .env(TOKEN_ENV, &self.session.token);
    }

    /// Enable handshakes with the outer command's absolute deadline, if bounded.
    pub(super) fn arm(&mut self, execution_deadline: Option<Instant>) -> io::Result<()> {
        if self.armed {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "session broker execution deadline is already armed",
            ));
        }
        self.control
            .as_ref()
            .expect("broker owns the control channel until drop")
            .send(execution_deadline)
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "session broker has ended"))?;
        self.armed = true;
        Ok(())
    }

    /// Snapshot of live joined connections.
    #[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
    pub(super) fn member_count(&self) -> usize {
        self.session.members.load(Ordering::Relaxed)
    }
}

impl Drop for SessionBroker {
    fn drop(&mut self) {
        self.control.take();
        if let Some(thread) = self.accept_thread.take() {
            let _ = thread.join();
        }
    }
}

struct Connection {
    socket: UnixStream,
    thread: JoinHandle<()>,
}

fn reap_finished(connections: &mut Vec<Connection>) {
    while let Some(index) = connections
        .iter()
        .position(|entry| entry.thread.is_finished())
    {
        let _ = connections.swap_remove(index).thread.join();
    }
}

#[allow(
    clippy::needless_pass_by_value,
    reason = "The accept thread owns the receiver and session for its lifetime"
)]
fn accept_connections(
    listener: UnixListener,
    live_lock: File,
    commands: Receiver<Option<Instant>>,
    session: Arc<Session>,
) {
    let Ok(deadline) = commands.recv() else {
        return;
    };
    let mut connections: Vec<Connection> = Vec::new();
    let mut next_id = 1u64;
    'accept: while commands.try_recv() == Err(TryRecvError::Empty) {
        reap_finished(&mut connections);
        loop {
            if commands.try_recv() != Err(TryRecvError::Empty) {
                break 'accept;
            }
            match listener.accept() {
                Ok((stream, _)) => {
                    if connections.len() >= MAX_CONNECTIONS {
                        reap_finished(&mut connections);
                    }
                    if connections.len() >= MAX_CONNECTIONS {
                        // Refuse excess connections without allocating workers.
                        continue;
                    }
                    let Ok(socket) = stream.try_clone() else {
                        continue;
                    };
                    let id = next_id;
                    let Some(successor) = id.checked_add(1) else {
                        break 'accept;
                    };
                    next_id = successor;
                    let session = Arc::clone(&session);
                    if let Ok(thread) = thread::Builder::new()
                        .name("oxide-session-peer".into())
                        .spawn(move || {
                            let _ = serve(stream, &session, id, deadline);
                        })
                    {
                        connections.push(Connection { socket, thread });
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => break 'accept,
            }
        }
        if commands.recv_timeout(ACCEPT_INTERVAL) != Err(RecvTimeoutError::Timeout) {
            break;
        }
    }

    drop(listener);
    drop(live_lock);
    for entry in &connections {
        let _ = entry.socket.shutdown(Shutdown::Both);
    }
    for entry in connections {
        let _ = entry.thread.join();
    }
}

fn remaining_ms(deadline: Option<Instant>) -> Option<u64> {
    deadline.map(|at| {
        u64::try_from(at.saturating_duration_since(Instant::now()).as_millis()).unwrap_or(u64::MAX)
    })
}

struct Member<'a>(&'a AtomicUsize);

impl<'a> Member<'a> {
    fn join(members: &'a AtomicUsize) -> Self {
        members.fetch_add(1, Ordering::Relaxed);
        Self(members)
    }
}

impl Drop for Member<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

#[allow(
    clippy::needless_pass_by_value,
    reason = "The worker owns and closes its connection"
)]
fn serve(
    stream: UnixStream,
    session: &Session,
    id: u64,
    deadline: Option<Instant>,
) -> io::Result<()> {
    // The accept thread holds a duplicate to interrupt blocking I/O at shutdown.
    // Shut down here as well so refusal or release is visible before reaping.
    let mut reader = BufReader::new(&stream);
    // Accepted sockets may inherit nonblocking mode from the listener.
    let result = stream
        .set_nonblocking(false)
        .and_then(|()| serve_request(&mut reader, session, id, deadline));
    let _ = stream.shutdown(Shutdown::Both);
    result
}

fn serve_request(
    reader: &mut BufReader<&UnixStream>,
    session: &Session,
    id: u64,
    deadline: Option<Instant>,
) -> io::Result<()> {
    let stream = *reader.get_ref();
    check_peer(stream)?;
    stream.set_read_timeout(Some(AUTH_READ_TIMEOUT))?;
    let received_at = Instant::now();
    let Some(request) = wire::read::<Request>(reader)? else {
        return Ok(());
    };
    stream.set_read_timeout(None)?;

    match request {
        Request::Join { token } if tokens_match(&session.token, &token) => {
            let member = Member::join(&session.members);
            wire::write(
                &mut &*stream,
                Response::Joined(Joined {
                    session_id: session.id.clone(),
                    member_id: id,
                    remaining_execution_ms: remaining_ms(deadline),
                    permit_mode: session.permit_mode,
                }),
            )?;
            match wire::read(reader)? {
                None => Ok(()),
                Some(Request::Release { member_id }) if member_id == id => {
                    drop(member);
                    wire::write(&mut &*stream, Response::Released {})
                }
                _ => Err(wire::invalid("unexpected session member request")),
            }
        }
        Request::BorrowPermit {
            token,
            admission_ms,
        } if tokens_match(&session.token, &token) => {
            let admission = reported_deadline(received_at, admission_ms)?;
            let wait = BorrowWait {
                peer: stream,
                deadline: admission.into_iter().chain(deadline).min(),
            };
            if reader.buffer().is_empty() {
                serve_borrow(reader, session.permits.as_ref(), id, deadline, &wait)
            } else {
                Err(wire::invalid("unexpected data after the permit request"))
            }
        }
        _ => Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "session broker authentication refused",
        )),
    }
}

fn serve_borrow(
    reader: &mut BufReader<&UnixStream>,
    permits: &dyn PermitController,
    id: u64,
    deadline: Option<Instant>,
    wait: &BorrowWait<'_>,
) -> io::Result<()> {
    let mut stream = *reader.get_ref();
    let _grant = match wait
        .check()
        .and_then(|()| permits.borrow(id, wait))
        .and_then(|grant| {
            wait.check()?;
            Ok(grant)
        }) {
        Ok(grant) => grant,
        Err(reason) => {
            if socket_ready(stream, Duration::ZERO)? {
                return Err(wire::invalid(
                    "permit borrower disconnected or sent unexpected data",
                ));
            }
            return wire::write(&mut stream, Response::PermitDenied { reason });
        }
    };
    wire::write(
        &mut stream,
        Response::PermitGranted(PermitGranted {
            borrow_id: id,
            remaining_execution_ms: remaining_ms(deadline),
        }),
    )?;
    if !reader.fill_buf()?.is_empty() {
        return Err(wire::invalid("unexpected permit borrower request"));
    }
    Ok(())
}

/// A live grant. Closing the socket releases its membership or borrowed permit.
#[derive(Debug)]
pub(super) struct SessionClient {
    reader: BufReader<UnixStream>,
    member_id: Option<u64>,
}

#[derive(Debug)]
pub(super) enum BorrowOutcome {
    Granted {
        client: SessionClient,
        permit: PermitGranted,
    },
    Denied {
        reason: PermitDenial,
    },
}

fn reported_deadline(sent: Instant, remaining_ms: Option<u64>) -> io::Result<Option<Instant>> {
    remaining_ms
        .map(|ms| {
            sent.checked_add(Duration::from_millis(ms))
                .ok_or_else(|| wire::invalid("invalid outer Oxide deadline"))
        })
        .transpose()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RetryOutcome {
    Saturated,
    #[cfg(target_os = "macos")]
    AmbiguousRefusal,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SaturationAction {
    Retry(RetryOutcome),
    Fail,
}

/// Non-blocking connect reports backlog saturation as `EAGAIN`/`EWOULDBLOCK` on
/// Linux (instead of blocking indefinitely in `unix_wait_for_peer`) and as
/// `ECONNREFUSED` (or `EAGAIN`/`EWOULDBLOCK`) on macOS. On macOS, `ECONNREFUSED`
/// with a held `live` lock is unambiguously saturation, an unlocked `live` lock
/// fails immediately as closed, and a missing `live` lock (such as an older
/// protocol-v1 broker) still retries and reports the ambiguity if retries run out.
fn classify_connect_error(path: &Path, error: &io::Error) -> SaturationAction {
    if error.kind() == io::ErrorKind::WouldBlock {
        return SaturationAction::Retry(RetryOutcome::Saturated);
    }
    #[cfg(target_os = "macos")]
    if error.kind() == io::ErrorKind::ConnectionRefused {
        return match broker_liveness(path) {
            BrokerLiveness::Live => SaturationAction::Retry(RetryOutcome::Saturated),
            BrokerLiveness::Unknown => SaturationAction::Retry(RetryOutcome::AmbiguousRefusal),
            BrokerLiveness::Closed => SaturationAction::Fail,
        };
    }
    #[cfg(not(target_os = "macos"))]
    let _ = path;
    SaturationAction::Fail
}

fn saturation_error(outcome: RetryOutcome, kind: io::ErrorKind) -> io::Error {
    let message = match outcome {
        RetryOutcome::Saturated => "the outer session's broker was saturated",
        #[cfg(target_os = "macos")]
        RetryOutcome::AmbiguousRefusal => {
            "the outer session's broker was saturated or refused the connection"
        }
    };
    io::Error::new(kind, message)
}

fn retry_exhausted_error(
    last_retry: Option<(RetryOutcome, io::ErrorKind)>,
    fallback: Option<io::Error>,
) -> io::Error {
    if let Some((outcome, kind)) = last_retry {
        return saturation_error(outcome, kind);
    }
    fallback.unwrap_or_else(|| io::Error::from(io::ErrorKind::TimedOut))
}

#[allow(
    unsafe_code,
    reason = "Calls libc poll and getsockopt for nonblocking connect"
)]
fn wait_connect_ready(stream: &UnixStream, deadline: Instant) -> io::Result<()> {
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::from(io::ErrorKind::WouldBlock));
        }
        let mut poll = libc::pollfd {
            fd: stream.as_raw_fd(),
            events: libc::POLLOUT,
            revents: 0,
        };
        let timeout = i32::try_from(remaining.as_millis()).unwrap_or(i32::MAX);
        // SAFETY: one valid pollfd and a bounded, nonnegative timeout.
        let ready = unsafe { libc::poll(&raw mut poll, 1, timeout) };
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        if ready == 0 {
            return Err(io::Error::from(io::ErrorKind::WouldBlock));
        }
        let mut err: libc::c_int = 0;
        let mut len = libc::socklen_t::try_from(std::mem::size_of::<libc::c_int>())
            .expect("c_int size fits in socklen_t");
        // SAFETY: `stream` is open and `err`/`len` are valid writable storage for SO_ERROR.
        if unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_ERROR,
                (&raw mut err).cast(),
                &raw mut len,
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
        if err == 0 {
            return Ok(());
        }
        return Err(io::Error::from_raw_os_error(err));
    }
}

/// Connect using a non-blocking socket so backlog saturation never blocks
/// indefinitely on Linux, then restore blocking mode before peer checks and I/O.
#[allow(
    unsafe_code,
    reason = "Creates a nonblocking Unix socket for bounded connect retries"
)]
fn connect_once(path: &Path, deadline: Instant) -> io::Result<UnixStream> {
    use std::os::fd::{FromRawFd, OwnedFd};

    let bytes = path.as_os_str().as_bytes();
    if bytes.len() > MAX_SOCKET_PATH_BYTES || bytes.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "session broker requires an absolute socket path of at most {MAX_SOCKET_PATH_BYTES} bytes without NUL"
            ),
        ));
    }

    // SAFETY: zero-initialized `sockaddr_un` is valid before setting `sun_family` and `sun_path`.
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    address.sun_family = libc::sa_family_t::try_from(libc::AF_UNIX).expect("AF_UNIX fits");
    // SAFETY: `bytes.len() <= MAX_SOCKET_PATH_BYTES < address.sun_path.len()`,
    // so the copy stays within `sun_path` and leaves at least one NUL byte.
    unsafe {
        std::ptr::copy_nonoverlapping(
            bytes.as_ptr(),
            address.sun_path.as_mut_ptr().cast::<u8>(),
            bytes.len(),
        );
    }
    let address_len = std::mem::offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1;
    let address_len = libc::socklen_t::try_from(address_len)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "socket path too long"))?;
    #[cfg(target_os = "macos")]
    {
        address.sun_len = u8::try_from(address_len)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "socket path too long"))?;
    }

    // SAFETY: `AF_UNIX`, `SOCK_STREAM`, `0` are valid arguments to `socket(2)`.
    let raw_fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
    if raw_fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw_fd` is a newly created, uniquely owned socket descriptor.
    let owned = unsafe { OwnedFd::from_raw_fd(raw_fd) };
    // SAFETY: `owned` is an open descriptor; `F_SETFD` with `FD_CLOEXEC` is valid.
    if unsafe { libc::fcntl(owned.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } != 0 {
        return Err(io::Error::last_os_error());
    }

    let stream = UnixStream::from(owned);
    stream.set_nonblocking(true)?;
    // SAFETY: `address` is initialized for `address_len` bytes and `stream` is valid.
    let status =
        unsafe { libc::connect(stream.as_raw_fd(), (&raw const address).cast(), address_len) };
    if status != 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::EINPROGRESS) {
            wait_connect_ready(&stream, deadline)?;
        } else {
            return Err(error);
        }
    }

    stream.set_nonblocking(false)?;
    Ok(stream)
}

fn connect_with_retry_using(
    deadline: Option<Instant>,
    check: impl FnMut() -> io::Result<()>,
    connect: impl FnMut(Instant) -> io::Result<UnixStream>,
    classify: impl FnMut(&io::Error) -> SaturationAction,
) -> io::Result<UnixStream> {
    connect_with_retry_clock(
        deadline,
        check,
        connect,
        classify,
        Instant::now,
        thread::sleep,
    )
}

fn connect_with_retry_clock(
    deadline: Option<Instant>,
    mut check: impl FnMut() -> io::Result<()>,
    mut connect: impl FnMut(Instant) -> io::Result<UnixStream>,
    mut classify: impl FnMut(&io::Error) -> SaturationAction,
    mut now: impl FnMut() -> Instant,
    mut sleep: impl FnMut(Duration),
) -> io::Result<UnixStream> {
    let retry_deadline = now() + CONNECT_RETRY_TIMEOUT;
    let bound = deadline.map_or(retry_deadline, |limit| limit.min(retry_deadline));
    let mut backoff = CONNECT_INITIAL_BACKOFF;
    let mut last_retry: Option<(RetryOutcome, io::ErrorKind)> = None;
    let mut last_interrupted: Option<io::Error> = None;
    loop {
        check()?;
        if now() >= bound {
            return Err(retry_exhausted_error(last_retry, last_interrupted));
        }
        match connect(bound) {
            Ok(stream) => return Ok(stream),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                last_interrupted = Some(error);
            }
            Err(error) => match classify(&error) {
                SaturationAction::Retry(outcome) => {
                    let Some(remaining) = bound.checked_duration_since(now()) else {
                        return Err(saturation_error(outcome, error.kind()));
                    };
                    if remaining <= backoff {
                        return Err(saturation_error(outcome, error.kind()));
                    }
                    last_retry = Some((outcome, error.kind()));
                    sleep(backoff);
                    backoff = (backoff * 2).min(CONNECT_MAX_BACKOFF);
                }
                SaturationAction::Fail => return Err(error),
            },
        }
    }
}

impl SessionClient {
    fn live(reader: BufReader<UnixStream>, member_id: Option<u64>) -> io::Result<Self> {
        reader.get_ref().set_read_timeout(None)?;
        Ok(Self { reader, member_id })
    }

    fn open(
        path: &Path,
        request: Request,
        deadline: Option<Instant>,
        check: impl FnMut() -> io::Result<()>,
    ) -> io::Result<BufReader<UnixStream>> {
        check_socket_path(path)?;
        let mut stream = connect_with_retry_using(
            deadline,
            check,
            |bound| connect_once(path, bound),
            |error| classify_connect_error(path, error),
        )?;
        check_peer(&stream)?;
        stream.set_read_timeout(Some(AUTH_READ_TIMEOUT))?;
        stream.set_write_timeout(Some(AUTH_READ_TIMEOUT))?;
        wire::write(&mut stream, request)?;
        Ok(BufReader::new(stream))
    }

    fn read_response(reader: &mut BufReader<UnixStream>) -> io::Result<Response> {
        wire::read(reader)?.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "session broker closed the connection",
            )
        })
    }

    /// Join using the endpoint inherited from the parent.
    pub(super) fn join(path: &Path, token: &str) -> io::Result<(Self, Joined)> {
        Self::join_within(path, token, crate::budget::admission_deadline(), || {
            if crate::process::received_signal().is_some() {
                return Err(io::Error::from(io::ErrorKind::Interrupted));
            }
            Ok(())
        })
    }

    fn join_within(
        path: &Path,
        token: &str,
        deadline: Option<Instant>,
        check: impl FnMut() -> io::Result<()>,
    ) -> io::Result<(Self, Joined)> {
        let mut reader = Self::open(
            path,
            Request::Join {
                token: token.into(),
            },
            deadline,
            check,
        )?;
        let Response::Joined(joined) = Self::read_response(&mut reader)? else {
            return Err(wire::invalid("expected a session join response"));
        };
        let client = Self::live(reader, Some(joined.member_id))?;
        Ok((client, joined))
    }

    /// Request a permit on a separate, connection-scoped grant.
    fn borrow_permit(
        path: &Path,
        token: &str,
        deadline: Option<Instant>,
        mut check: impl FnMut() -> io::Result<()>,
    ) -> io::Result<BorrowOutcome> {
        let mut reader = Self::open(
            path,
            Request::BorrowPermit {
                token: token.into(),
                admission_ms: remaining_ms(deadline),
            },
            deadline,
            &mut check,
        )?;
        loop {
            check()?;
            if remaining_ms(deadline) == Some(0) {
                return Ok(BorrowOutcome::Denied {
                    reason: PermitDenial::DeadlineExpired,
                });
            }
            if socket_ready(reader.get_ref(), time_left(deadline, BORROW_POLL))? {
                check()?;
                break;
            }
        }
        match Self::read_response(&mut reader)? {
            Response::PermitGranted(permit) => Ok(BorrowOutcome::Granted {
                client: Self::live(reader, None)?,
                permit,
            }),
            Response::PermitDenied { reason } => Ok(BorrowOutcome::Denied { reason }),
            _ => Err(wire::invalid("expected a session permit response")),
        }
    }

    /// Release a member with acknowledgement, or close a borrowed permit socket.
    pub(super) fn release(mut self) -> io::Result<()> {
        if let Some(member_id) = self.member_id {
            self.reader
                .get_ref()
                .set_read_timeout(Some(AUTH_READ_TIMEOUT))?;
            wire::write(&mut self.reader.get_ref(), Request::Release { member_id })?;
            if !matches!(
                Self::read_response(&mut self.reader)?,
                Response::Released {}
            ) {
                return Err(wire::invalid("expected a session release acknowledgement"));
            }
        }
        Ok(())
    }

    /// Wait for EOF from the parent. Any read error also invalidates the grant.
    #[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
    pub(super) fn wait_for_end(mut self) -> io::Result<()> {
        if !self.reader.fill_buf()?.is_empty() {
            return Err(wire::invalid("unexpected session broker message"));
        }
        Ok(())
    }

    fn check_live(&self) -> io::Result<()> {
        if self.reader.buffer().is_empty() && !socket_ready(self.reader.get_ref(), Duration::ZERO)?
        {
            Ok(())
        } else {
            Err(wire::invalid("socket closed or sent unexpected data"))
        }
    }
}

#[derive(Clone)]
pub(super) struct PermitRelay {
    path: PathBuf,
    token: String,
}

impl PermitController for PermitRelay {
    fn borrow(&self, _: u64, wait: &BorrowWait<'_>) -> Result<PermitGrant, PermitDenial> {
        let response = SessionClient::borrow_permit(&self.path, &self.token, wait.deadline, || {
            wait.check()
                .map_err(|_| io::Error::from(io::ErrorKind::Interrupted))
        });
        wait.check()?;
        match response.map_err(|_| PermitDenial::Unavailable)? {
            BorrowOutcome::Granted { client, .. } => Ok(Box::new(client)),
            BorrowOutcome::Denied { reason } => Err(reason),
        }
    }
}

pub(super) enum BorrowStop {
    Admission,
    Signal(i32),
    Failed(String),
}

/// A second handle on a joined session's socket, for another thread to watch.
pub(super) struct SessionWatch(UnixStream);

impl SessionWatch {
    /// Whether the outer command closed the session, as
    /// [`JoinedSession::check_live`] judges it.
    pub(super) fn ended(&self) -> bool {
        socket_ready(&self.0, Duration::ZERO).unwrap_or(true)
    }
}

/// A command's authenticated membership and conservative local deadline.
pub(super) struct JoinedSession {
    client: SessionClient,
    relay: Option<PermitRelay>,
    permit: RefCell<Option<SessionClient>>,
    pub(super) deadline: Option<Instant>,
}

impl JoinedSession {
    pub(super) fn from_env() -> Result<Option<Self>, String> {
        let endpoint = std::env::var_os(BROKER_ENV);
        let token = std::env::var_os(TOKEN_ENV);
        let (path, token) = match (endpoint.as_deref(), token.as_deref()) {
            (None, None) => return Ok(None),
            (Some(path), Some(token)) => (Path::new(path), token),
            _ => {
                return Err(format!(
                    "nested Oxide requires both {BROKER_ENV} and {TOKEN_ENV}"
                ))
            }
        };
        if !SUPPORTED {
            return Err(format!(
                "cannot join the outer Oxide session: {}",
                unsupported()
            ));
        }
        let token = token
            .to_str()
            .filter(|token| {
                token.len() == TOKEN_HEX_BYTES
                    && token
                        .bytes()
                        .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
            })
            .ok_or("invalid outer Oxide session token")?;
        // Anchor before sending Join so time in transit can only shorten the
        // advertised interval. A descendant cannot move this deadline later.
        let sent = Instant::now();
        let (client, joined) = SessionClient::join(path, token)
            .map_err(|error| format!("cannot join the outer Oxide session: {error}"))?;
        let deadline = reported_deadline(sent, joined.remaining_execution_ms)
            .map_err(|error| error.to_string())?;
        let relay = (joined.permit_mode == PermitMode::BorrowRequired).then(|| PermitRelay {
            path: path.into(),
            token: token.into(),
        });
        Ok(Some(Self {
            client,
            relay,
            permit: RefCell::new(None),
            deadline,
        }))
    }

    pub(super) fn relay(&self) -> Option<PermitRelay> {
        self.relay.clone()
    }

    pub(super) fn borrow(&self) -> Result<(), BorrowStop> {
        let Some(relay) = &self.relay else {
            return Ok(());
        };
        let response = SessionClient::borrow_permit(
            &relay.path,
            &relay.token,
            crate::budget::admission_deadline(),
            || {
                self.client.check_live()?;
                if crate::process::received_signal().is_some() {
                    return Err(io::Error::from(io::ErrorKind::Interrupted));
                }
                Ok(())
            },
        );
        if crate::budget::admission_expired() {
            return Err(BorrowStop::Admission);
        }
        if let Some(signal) = crate::process::received_signal() {
            return Err(BorrowStop::Signal(signal));
        }
        match response {
            Ok(BorrowOutcome::Granted { client, permit }) => {
                // The Join anchored this same outer clock, before the wait.
                // A grant never starts a fresh clock.
                if permit.remaining_execution_ms == Some(0) || crate::budget::admission_expired() {
                    return Err(BorrowStop::Admission);
                }
                *self.permit.borrow_mut() = Some(client);
                Ok(())
            }
            Ok(BorrowOutcome::Denied {
                reason: PermitDenial::DeadlineExpired,
            }) => Err(BorrowStop::Admission),
            Ok(BorrowOutcome::Denied { reason }) => Err(BorrowStop::Failed(format!(
                "the outer Oxide session denied the build permit ({reason:?})"
            ))),
            Err(error) => Err(BorrowStop::Failed(format!(
                "cannot borrow an Oxide build permit: {error}"
            ))),
        }
    }

    pub(super) fn return_permit(&self) {
        self.permit.borrow_mut().take();
    }

    pub(super) fn check_live(&self) -> Result<(), String> {
        let check = self.client.check_live().and_then(|()| {
            self.permit
                .borrow()
                .as_ref()
                .map_or(Ok(()), SessionClient::check_live)
        });
        check.map_err(|error| format!("the outer Oxide session: {error}"))
    }

    pub(super) fn watch(&self) -> Result<SessionWatch, String> {
        self.client
            .reader
            .get_ref()
            .try_clone()
            .map(SessionWatch)
            .map_err(|error| format!("cannot watch the outer Oxide session: {error}"))
    }

    pub(super) fn release(self) -> io::Result<()> {
        self.return_permit();
        self.client.release()
    }
}
