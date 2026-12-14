use super::*;

fn scratch_root() -> PathBuf {
    crate::test_fixture::task_scratch_dir()
}

/// A fixture directory that stays under the scratch root at any depth. It is
/// never moved to a fallback, because fixtures stay under the task TMPDIR.
fn fixture_dir() -> SocketDirectory {
    let root = scratch_root().canonicalize().unwrap();
    super::socket_root::verify(&root).unwrap();
    SocketDirectory::make(&root, DEFAULT_PREFIX).unwrap()
}

/// A root whose derived socket path is over the bound at any scratch depth.
fn overlong_root(fixture: &SocketDirectory) -> PathBuf {
    fixture.path.join("long-root".repeat(15))
}

fn bound(mode: PermitMode, permits: impl PermitController) -> SessionBroker {
    SessionBroker::bind(&scratch_root(), mode, permits).unwrap()
}

fn broker(deadline: Option<Instant>) -> SessionBroker {
    let mut broker = bound(PermitMode::Inherited, DenyBorrowing);
    broker.arm(deadline).unwrap();
    broker
}

fn join(broker: &SessionBroker) -> (SessionClient, Joined) {
    SessionClient::join(&broker.directory.socket(), &broker.session.token).unwrap()
}

#[test]
fn join_and_release_use_the_advertised_endpoint() {
    let broker = broker(None);
    let mut command = Command::new("oxide");
    broker.apply(&mut command);
    let inherited: std::collections::HashMap<_, _> = command.get_envs().collect();
    let path = Path::new(inherited[OsStr::new(BROKER_ENV)].unwrap());
    let token = inherited[OsStr::new(TOKEN_ENV)].unwrap().to_str().unwrap();
    assert_eq!(token.len(), TOKEN_HEX_BYTES);
    assert!(token.bytes().all(|byte| byte.is_ascii_hexdigit()));
    let (client, joined) = SessionClient::join(path, token).unwrap();
    assert_eq!(
        joined,
        Joined {
            session_id: broker.session.id.clone(),
            member_id: 1,
            remaining_execution_ms: None,
            permit_mode: PermitMode::Inherited,
        }
    );
    assert_eq!(broker.member_count(), 1);
    client.release().unwrap();
    assert_eq!(broker.member_count(), 0);
}

#[test]
fn handshakes_wait_for_the_fixed_execution_deadline() {
    use std::io::Write;

    let mut broker = bound(PermitMode::Inherited, DenyBorrowing);
    let mut socket = UnixStream::connect(broker.directory.socket()).unwrap();
    writeln!(
        socket,
        r#"{{"version":1,"body":{{"type":"join","token":"{}"}}}}"#,
        broker.session.token
    )
    .unwrap();
    socket.set_nonblocking(true).unwrap();
    assert_eq!(
        socket.read(&mut [0u8]).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    socket.set_nonblocking(false).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(30);
    broker.arm(Some(deadline)).unwrap();
    assert_eq!(
        broker.arm(None).unwrap_err().kind(),
        io::ErrorKind::AlreadyExists
    );
    let mut reply = String::new();
    BufReader::new(socket).read_line(&mut reply).unwrap();
    let frame: serde_json::Value = serde_json::from_str(&reply).unwrap();
    assert_eq!(frame["version"], 1);
    assert_eq!(frame["body"]["type"], "joined");
    let first_ms = frame["body"]["remaining_execution_ms"].as_u64().unwrap();
    assert!(first_ms <= 30_000);
    thread::sleep(Duration::from_millis(30));
    let (_client, joined) = join(&broker);
    assert!(joined.remaining_execution_ms.unwrap() < first_ms);

    let expired = self::broker(Some(Instant::now()));
    let (_client, joined) = join(&expired);
    assert_eq!(joined.remaining_execution_ms, Some(0));
}

fn assert_refused(broker: &SessionBroker, bytes: &[u8]) {
    use std::io::Write;

    let mut socket = UnixStream::connect(broker.directory.socket()).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    if let Err(error) = socket.write_all(bytes) {
        assert!(matches!(
            error.kind(),
            io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
        ));
    }
    match socket.read(&mut [0u8]) {
        Ok(0) => {}
        Err(error) if error.kind() == io::ErrorKind::ConnectionReset => {}
        result => panic!("invalid frame did not close without a response: {result:?}"),
    }
    assert_eq!(broker.member_count(), 0);
}

#[test]
fn a_session_watch_sees_the_outer_command_end() {
    let broker = broker(None);
    let (client, _) = join(&broker);
    let session = JoinedSession {
        client,
        relay: None,
        permit: RefCell::new(None),
        deadline: None,
    };
    let watch = session.watch().unwrap();
    assert!(!watch.ended());
    drop(broker);
    assert!(watch.ended());
}

#[test]
fn rejects_an_incorrect_token_of_the_right_length() {
    let broker = broker(None);
    let mut wrong_token = broker.session.token.clone().into_bytes();
    wrong_token[0] = if wrong_token[0] == b'0' { b'1' } else { b'0' };
    let wrong_token = String::from_utf8(wrong_token).unwrap();
    let error = SessionClient::join(&broker.directory.socket(), &wrong_token).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
    assert_eq!(broker.member_count(), 0);
}

#[test]
fn rejects_oversized_malformed_and_unknown_version_frames() {
    let broker = broker(None);
    let join = format!(
        r#"{{"version":1,"body":{{"type":"join","token":"{}"}}}}"#,
        broker.session.token
    );

    let mut oversized = join.clone().into_bytes();
    oversized.resize(wire::MAX_FRAME_BYTES, b' ');
    oversized.push(b'\n');
    assert_refused(&broker, &oversized);
    assert_refused(&broker, b"{broken\n");
    assert_refused(
        &broker,
        format!("{}\n", join.replace("\"version\":1", "\"version\":2")).as_bytes(),
    );
    assert_refused(
        &broker,
        format!("{},\"extra\":0}}\n", join.strip_suffix('}').unwrap()).as_bytes(),
    );

    let (client, _) = self::join(&broker);
    client.release().unwrap();
}

#[test]
fn disconnect_cleans_up_a_joined_member() {
    let broker = broker(None);
    let (client, _) = join(&broker);
    assert_eq!(broker.member_count(), 1);
    drop(client);
    let until = Instant::now() + Duration::from_secs(2);
    while broker.member_count() != 0 {
        assert!(Instant::now() < until, "disconnected member stayed active");
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn drop_closes_live_sockets_and_removes_only_the_private_directory() {
    let broker = broker(None);
    let directory = broker.directory.path.clone();
    let socket = broker.directory.socket();
    let (client, _) = join(&broker);
    client
        .reader
        .get_ref()
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let mut pending = UnixStream::connect(&socket).unwrap();
    pending
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();

    drop(broker);
    client.wait_for_end().unwrap();
    match pending.read(&mut [0]) {
        Ok(0) => {}
        Err(error) if error.kind() == io::ErrorKind::ConnectionReset => {}
        result => panic!("pending connection survived shutdown: {result:?}"),
    }
    assert!(!socket.exists());
    assert!(!directory.exists());
    assert!(directory.parent().unwrap().is_dir());
}

#[test]
fn socket_directory_is_private_and_unarmed_drop_cleans_it() {
    let broker = bound(PermitMode::Inherited, DenyBorrowing);
    let directory = broker.directory.path.clone();
    assert_eq!(
        fs::metadata(&directory).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert!(broker.directory.socket().exists());
    drop(broker);
    assert!(!directory.exists());
}

/// An overlong root binds in a private fallback, and the root gets nothing.
/// The fallback is the platform's real temporary directory, which the socket
/// bound makes the only short place at any scratch depth.
#[test]
fn an_overlong_root_binds_in_a_private_fallback_and_leaves_the_root_empty() {
    let fixture = fixture_dir();
    let root = overlong_root(&fixture);
    fs::create_dir(&root).unwrap();
    let broker = SessionBroker::bind(&root, PermitMode::Inherited, DenyBorrowing).unwrap();
    let directory = broker.directory.path.clone();
    assert!(!directory.starts_with(&root));
    assert!(directory
        .file_name()
        .unwrap()
        .to_string_lossy()
        .starts_with(&fallback_prefix()));
    assert_eq!(
        fs::metadata(&directory).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert!(broker.directory.socket().as_os_str().len() <= MAX_SOCKET_PATH_BYTES);
    assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
    drop(broker);
    assert!(!directory.exists(), "the fallback is removed on exit");
    fs::remove_dir(root).unwrap();
}

/// A writable, non-sticky directory that the fallback check must refuse.
fn writable_shared_dir(fixture: &SocketDirectory) -> PathBuf {
    let shared = fixture.path.join("shared");
    fs::create_dir(&shared).unwrap();
    fs::set_permissions(&shared, Permissions::from_mode(0o770)).unwrap();
    shared.canonicalize().unwrap()
}

/// Report a dynamic path-length gate outside libtest's captured output.
fn report_gate(test: &str, decision: &str) {
    let _ = Command::new("/bin/sh")
        .arg("-c")
        .arg("printf '%s\\n' \"$1\" >&2")
        .arg("gate")
        .arg(format!("{test}: {decision}"))
        .status();
}

#[test]
fn an_unsafe_fallback_is_refused_and_the_error_names_both_paths() {
    let fixture = fixture_dir();
    let shared = writable_shared_dir(&fixture);
    let root = overlong_root(&fixture);
    fs::create_dir(&root).unwrap();

    let error = SessionBroker::bind_with(
        &root,
        std::slice::from_ref(&shared),
        PermitMode::Inherited,
        DenyBorrowing,
    )
    .err()
    .expect("a writable fallback should refuse binding");
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    let message = error.to_string();
    assert!(message.contains(&shared.display().to_string()), "{message}");
    let derived = root.join("ox.XXXXXX").join(SOCKET_NAME);
    assert!(
        message.contains(&derived.display().to_string()),
        "{message}"
    );
    assert_eq!(fs::read_dir(&shared).unwrap().count(), 0);
    assert_eq!(fs::read_dir(&root).unwrap().count(), 0);

    fs::set_permissions(&shared, Permissions::from_mode(0o700)).unwrap();
    fs::remove_dir(shared).unwrap();
    fs::remove_dir(root).unwrap();
}

#[test]
fn an_untrusted_root_falls_back_to_a_trusted_base() {
    let safe = scratch_root().canonicalize().unwrap();
    let prefix = fallback_prefix();
    let fallback_socket = safe.join(format!("{prefix}XXXXXX")).join(SOCKET_NAME);
    if !socket_fits(&safe, &prefix) {
        report_gate(
            "an_untrusted_root_falls_back_to_a_trusted_base",
            &format!(
                "skipped; fallback socket path is {} bytes, over the {MAX_SOCKET_PATH_BYTES}-byte limit at this scratch depth",
                fallback_socket.as_os_str().len()
            ),
        );
        return;
    }
    report_gate(
        "an_untrusted_root_falls_back_to_a_trusted_base",
        &format!(
            "runs; fallback socket path is {} bytes, within the {MAX_SOCKET_PATH_BYTES}-byte limit",
            fallback_socket.as_os_str().len()
        ),
    );

    let fixture = fixture_dir();
    let shared = writable_shared_dir(&fixture);
    let root = shared.join("root");
    fs::create_dir(&root).unwrap();

    let directory = SocketDirectory::create(&root, std::slice::from_ref(&safe)).unwrap();
    assert_eq!(directory.path.parent().unwrap(), safe);
    assert_eq!(
        fs::metadata(&directory.path).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
    drop(directory);
    fs::remove_dir(root).unwrap();
    fs::set_permissions(&shared, Permissions::from_mode(0o700)).unwrap();
    fs::remove_dir(shared).unwrap();
}

#[test]
fn an_untrusted_root_and_unsafe_fallback_report_both_reasons() {
    let fixture = fixture_dir();
    let shared = writable_shared_dir(&fixture);
    let root = shared.join("root");
    fs::create_dir(&root).unwrap();
    let unsafe_base = shared.join("fallback");
    fs::create_dir(&unsafe_base).unwrap();

    let error = SocketDirectory::create(&root, std::slice::from_ref(&unsafe_base))
        .err()
        .expect("both locations are untrusted");
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    let message = error.to_string();
    assert!(message.contains(&shared.display().to_string()), "{message}");
    assert!(
        message.contains(&unsafe_base.display().to_string()),
        "{message}"
    );
    assert_eq!(fs::read_dir(&unsafe_base).unwrap().count(), 0);

    fs::remove_dir(unsafe_base).unwrap();
    fs::remove_dir(root).unwrap();
    fs::set_permissions(&shared, Permissions::from_mode(0o700)).unwrap();
    fs::remove_dir(shared).unwrap();
}

/// A link is refused as a fallback even when it names a safe directory.
#[test]
fn a_link_as_the_fallback_is_refused_even_to_a_safe_directory() {
    let fixture = fixture_dir();
    let safe = fixture.path.clone();
    let planted = fixture.path.join("planted");
    std::os::unix::fs::symlink(&safe, &planted).unwrap();
    let root = overlong_root(&fixture);
    fs::create_dir(&root).unwrap();
    let entries_before = fs::read_dir(&safe).unwrap().count();

    let error = SessionBroker::bind_with(
        &root,
        std::slice::from_ref(&planted),
        PermitMode::Inherited,
        DenyBorrowing,
    )
    .err()
    .expect("a link should refuse binding");
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    assert!(error.to_string().contains("symbolic link"), "{error}");
    assert_eq!(fs::read_dir(&safe).unwrap().count(), entries_before);

    fs::remove_file(planted).unwrap();
    fs::remove_dir(root).unwrap();
}

/// The default location is kept exactly up to the socket bound. A parent of
/// N bytes puts its socket at N + 12 bytes: `/ox.XXXXXX/s` adds 12.
#[test]
fn the_default_location_is_chosen_up_to_the_socket_bound() {
    let at_bound = format!("/{}", "a".repeat(MAX_SOCKET_PATH_BYTES - 13));
    assert!(socket_fits(Path::new(&at_bound), DEFAULT_PREFIX));
    let over = format!("{at_bound}a");
    assert!(!socket_fits(Path::new(&over), DEFAULT_PREFIX));
}

/// A real bind places the socket inside its root exactly when the derived path
/// fits. The scratch root is the root here. At the normal short scratch depth
/// it fits, so a regression that always chose the fallback fails this test. At
/// a depth too deep for the bound, it checks the converse.
#[test]
fn a_root_whose_socket_fits_hosts_the_socket_inside_it() {
    let fixture = fixture_dir();
    let root = fixture.path.clone();
    let fits = socket_fits(&root, DEFAULT_PREFIX);
    let broker = SessionBroker::bind(&root, PermitMode::Inherited, DenyBorrowing).unwrap();
    let directory = broker.directory.path.clone();
    let inside = directory.starts_with(&root);
    assert_eq!(
        inside, fits,
        "the default location is chosen exactly when the socket fits"
    );
    drop(broker);
    assert!(!directory.exists());
}

/// Tests the ancestor check, `socket_root::verify`, on the root directly. It
/// does not go through `bind`, so the result does not depend on how long the
/// temporary root is. `SocketDirectory::create` canonicalises the root and
/// verifies it before it decides between the default and a fallback location.
/// This test keeps the check
/// direct and needs no fixture at a deep scratch root.
#[test]
fn refuses_a_private_root_beneath_a_writable_nonsticky_ancestor() {
    let base = scratch_root().join(format!("ancestor-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let shared = base.join("shared");
    let root = shared.join("temp");
    fs::create_dir_all(&root).unwrap();
    fs::set_permissions(&root, Permissions::from_mode(0o700)).unwrap();
    fs::set_permissions(&shared, Permissions::from_mode(0o770)).unwrap();
    // Canonical paths, so the message's path matches the one verify reports.
    let root = root.canonicalize().unwrap();
    let shared = shared.canonicalize().unwrap();

    let error = socket_root::verify(&root).expect_err("the writable ancestor should refuse");
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    assert!(error.to_string().contains(&shared.display().to_string()));

    // A sticky parent protects entries owned by the trusted user.
    fs::set_permissions(&shared, Permissions::from_mode(0o1770)).unwrap();
    socket_root::verify(&root).unwrap();
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn socket_path_accepts_the_platform_limit_and_refuses_one_more_byte() {
    let accepted = format!("/{}", "a".repeat(MAX_SOCKET_PATH_BYTES - 1));
    assert_eq!(accepted.len(), MAX_SOCKET_PATH_BYTES);
    assert!(check_socket_path(Path::new(&accepted)).is_ok());
    let refused = format!("{accepted}a");
    assert_eq!(
        check_socket_path(Path::new(&refused)).unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );
    #[cfg(target_os = "macos")]
    assert_eq!(SUN_PATH_BYTES, 104);
    #[cfg(target_os = "linux")]
    assert_eq!(SUN_PATH_BYTES, 108);
}

#[cfg(target_os = "macos")]
#[test]
fn refuses_an_ancestor_with_an_acl_grant() {
    let fixture = fixture_dir();
    let root = fixture.path.join("temp");
    fs::create_dir(&root).unwrap();
    let output = Command::new("/bin/chmod")
        .args(["+a", "everyone allow delete_child"])
        .arg(&fixture.path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        fs::metadata(&fixture.path).unwrap().permissions().mode() & 0o777,
        0o700
    );

    let result = SessionBroker::bind_with(&root, &[], PermitMode::Inherited, DenyBorrowing);
    let error = result.err().expect("the ACL grant should refuse binding");
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    assert!(error.to_string().contains("ACL grants access"));
    assert!(fs::read_dir(&root).unwrap().next().is_none());
    fs::remove_dir(root).unwrap();
}

#[cfg(target_os = "linux")]
const ACL_USER_OBJ: u16 = 0x01;
#[cfg(target_os = "linux")]
const ACL_NAMED_USER: u16 = 0x02;
#[cfg(target_os = "linux")]
const ACL_GROUP_OBJ: u16 = 0x04;
#[cfg(target_os = "linux")]
const ACL_MASK: u16 = 0x10;
#[cfg(target_os = "linux")]
const ACL_OTHER: u16 = 0x20;
#[cfg(target_os = "linux")]
const ACL_NOBODY: u32 = 65534;
#[cfg(target_os = "linux")]
const ACL_UNDEFINED: u32 = u32::MAX;

/// Write a POSIX access ACL in the kernel's version-2 xattr encoding.
#[cfg(target_os = "linux")]
#[allow(unsafe_code, reason = "Calls libc lsetxattr")]
fn set_access_acl(path: &Path, entries: &[(u16, u16, u32)]) {
    let mut blob = 2u32.to_le_bytes().to_vec();
    for &(tag, perm, id) in entries {
        blob.extend_from_slice(&tag.to_le_bytes());
        blob.extend_from_slice(&perm.to_le_bytes());
        blob.extend_from_slice(&id.to_le_bytes());
    }
    let path = CString::new(path.as_os_str().as_bytes()).unwrap();
    let attribute = c"system.posix_acl_access";
    // SAFETY: both names are NUL-terminated and `blob` is valid for its length.
    let status = unsafe {
        libc::lsetxattr(
            path.as_ptr(),
            attribute.as_ptr(),
            blob.as_ptr().cast(),
            blob.len(),
            0,
        )
    };
    assert_eq!(status, 0, "{}", io::Error::last_os_error());
}

/// A named writer on a sticky ancestor is an untrusted grant of write, which
/// refuses. The ACL's mask sets the group mode bits, so this ancestor is
/// group-writable and needs the sticky bit to reach the ACL check.
#[cfg(target_os = "linux")]
#[test]
fn refuses_an_ancestor_that_grants_write() {
    let fixture = fixture_dir();
    let root = fixture.path.join("temp");
    fs::create_dir(&root).unwrap();
    fs::set_permissions(&fixture.path, Permissions::from_mode(0o1770)).unwrap();
    set_access_acl(
        &fixture.path,
        &[
            (ACL_USER_OBJ, 7, ACL_UNDEFINED),
            (ACL_NAMED_USER, 7, ACL_NOBODY),
            (ACL_GROUP_OBJ, 0, ACL_UNDEFINED),
            (ACL_MASK, 7, ACL_UNDEFINED),
            (ACL_OTHER, 0, ACL_UNDEFINED),
        ],
    );

    let result = SessionBroker::bind_with(&root, &[], PermitMode::Inherited, DenyBorrowing);
    let error = result
        .err()
        .expect("the writable ACL should refuse binding");
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    assert_eq!(
        fs::metadata(&fixture.path).unwrap().permissions().mode() & 0o1000,
        0o1000,
        "the sticky bit should keep the mode check out of the way"
    );
    assert!(error.to_string().contains("ACL grants access"));
    fs::set_permissions(&fixture.path, Permissions::from_mode(0o700)).unwrap();
    fs::remove_dir(root).unwrap();
}

/// A read-and-traverse ancestor such as `/home` binds, as it does on CI runners.
#[cfg(target_os = "linux")]
#[test]
fn accepts_an_ancestor_that_grants_read_and_traverse() {
    let fixture = fixture_dir();
    let root = fixture.path.join("temp");
    fs::create_dir(&root).unwrap();
    set_access_acl(
        &fixture.path,
        &[
            (ACL_USER_OBJ, 7, ACL_UNDEFINED),
            (ACL_NAMED_USER, 5, ACL_NOBODY),
            (ACL_GROUP_OBJ, 5, ACL_UNDEFINED),
            (ACL_MASK, 5, ACL_UNDEFINED),
            (ACL_OTHER, 5, ACL_UNDEFINED),
        ],
    );

    let broker = SessionBroker::bind(&root, PermitMode::Inherited, DenyBorrowing)
        .expect("a read and traverse ancestor should bind");
    drop(broker);
    fs::remove_dir(root).unwrap();
}

/// The private socket directory refuses any entry for another principal.
#[cfg(target_os = "linux")]
#[test]
fn refuses_a_private_leaf_with_an_untrusted_entry() {
    let fixture = fixture_dir();
    let leaf = fixture.path.join("leaf");
    fs::create_dir(&leaf).unwrap();
    fs::set_permissions(&leaf, Permissions::from_mode(0o700)).unwrap();
    super::socket_root::verify_private_leaf(&leaf).unwrap();

    set_access_acl(
        &leaf,
        &[
            (ACL_USER_OBJ, 7, ACL_UNDEFINED),
            (ACL_NAMED_USER, 6, ACL_NOBODY),
            (ACL_GROUP_OBJ, 0, ACL_UNDEFINED),
            (ACL_MASK, 6, ACL_UNDEFINED),
            (ACL_OTHER, 0, ACL_UNDEFINED),
        ],
    );
    let error = super::socket_root::verify_private_leaf(&leaf)
        .expect_err("another principal's entry should refuse the leaf");
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    assert!(error.to_string().contains("another principal"));
    fs::remove_dir(leaf).unwrap();
}

struct OnePermit {
    borrowed: Arc<std::sync::Mutex<Option<u64>>>,
}

struct TestGrant {
    borrowed: Arc<std::sync::Mutex<Option<u64>>>,
    id: u64,
}

impl Drop for TestGrant {
    fn drop(&mut self) {
        assert_eq!(self.borrowed.lock().unwrap().take(), Some(self.id));
    }
}

impl PermitController for OnePermit {
    fn borrow(&self, id: u64, _: &BorrowWait<'_>) -> Result<PermitGrant, PermitDenial> {
        let mut borrowed = self.borrowed.lock().unwrap();
        if borrowed.is_some() {
            return Err(PermitDenial::Busy);
        }
        *borrowed = Some(id);
        Ok(Box::new(TestGrant {
            borrowed: Arc::clone(&self.borrowed),
            id,
        }))
    }
}

#[test]
fn permit_policy_controls_grant_and_broker_drop_returns_it() {
    let borrowed = Arc::new(std::sync::Mutex::new(None));
    let mut broker = bound(
        PermitMode::BorrowRequired,
        OnePermit {
            borrowed: Arc::clone(&borrowed),
        },
    );
    broker
        .arm(Some(Instant::now() + Duration::from_secs(30)))
        .unwrap();
    let path = broker.directory.socket();
    let token = &broker.session.token;
    let (_member, joined) = join(&broker);
    assert_eq!(joined.permit_mode, PermitMode::BorrowRequired);

    let BorrowOutcome::Granted { client, permit } =
        SessionClient::borrow_permit(&path, token, None, || Ok(())).unwrap()
    else {
        panic!("first borrower should get the available permit");
    };
    assert_eq!(*borrowed.lock().unwrap(), Some(permit.borrow_id));
    assert!(permit.remaining_execution_ms.unwrap() <= joined.remaining_execution_ms.unwrap());
    assert!(matches!(
        SessionClient::borrow_permit(&path, token, None, || Ok(())).unwrap(),
        BorrowOutcome::Denied {
            reason: PermitDenial::Busy
        }
    ));

    client.release().unwrap();
    let until = Instant::now() + Duration::from_secs(2);
    while borrowed.lock().unwrap().is_some() {
        assert!(
            Instant::now() < until,
            "disconnected borrower kept its permit"
        );
        thread::sleep(Duration::from_millis(5));
    }
    let BorrowOutcome::Granted { client, .. } =
        SessionClient::borrow_permit(&path, token, None, || Ok(())).unwrap()
    else {
        panic!("first borrower should have returned the permit");
    };
    drop(broker);
    client.wait_for_end().unwrap();
    assert_eq!(*borrowed.lock().unwrap(), None);
}

fn saturate_backlog(path: &Path) -> Vec<UnixStream> {
    let mut held = Vec::new();
    for _ in 0..512 {
        match connect_once(path, Instant::now() + Duration::from_secs(1)) {
            Ok(stream) => held.push(stream),
            Err(error)
                if !matches!(classify_connect_error(path, &error), SaturationAction::Fail) =>
            {
                assert!(
                    !held.is_empty(),
                    "backlog must accept at least one queued socket before saturating"
                );
                return held;
            }
            Err(error) => panic!("unexpected error while saturating backlog: {error}"),
        }
    }
    panic!("backlog did not saturate within 512 queued connections");
}

#[test]
fn join_retries_saturated_broker_backlog_then_succeeds() {
    let mut broker = SessionBroker::bind_with_backlog(
        &scratch_root(),
        &fallback_bases(),
        Some(4),
        PermitMode::Inherited,
        DenyBorrowing,
    )
    .unwrap();
    let path = broker.directory.socket();
    let token = broker.session.token.clone();
    let held = saturate_backlog(&path);
    let attempts = Arc::new(AtomicUsize::new(0));
    let seen_attempts = Arc::clone(&attempts);

    let releaser = thread::spawn(move || {
        while seen_attempts.load(Ordering::SeqCst) < 2 {
            thread::sleep(Duration::from_millis(5));
        }
        drop(held);
        broker.arm(None).unwrap();
        broker
    });

    let (client, joined) = SessionClient::join_within(
        &path,
        &token,
        Some(Instant::now() + Duration::from_secs(5)),
        || {
            attempts.fetch_add(1, Ordering::SeqCst);
            Ok(())
        },
    )
    .unwrap();
    assert!(
        attempts.load(Ordering::SeqCst) >= 2,
        "expected at least one retry after saturation"
    );
    assert_eq!(joined.permit_mode, PermitMode::Inherited);
    let broker = releaser.join().unwrap();
    assert_eq!(broker.member_count(), 1);
    client.release().unwrap();
    assert_eq!(broker.member_count(), 0);
}

#[test]
fn join_retries_saturated_old_style_listener_without_live_lock_then_succeeds() {
    let dir = fixture_dir();
    let socket = dir.socket();
    let token = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let listener = UnixListener::bind(&socket).unwrap();
    set_listen_backlog(&listener, 2).unwrap();
    listener.set_nonblocking(true).unwrap();

    let held = saturate_backlog(&socket);
    let queued = held.len();
    let attempts = Arc::new(AtomicUsize::new(0));
    let seen_attempts = Arc::clone(&attempts);

    let server = thread::spawn(move || {
        use std::io::Write;

        while seen_attempts.load(Ordering::SeqCst) < 2 {
            thread::sleep(Duration::from_millis(5));
        }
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
                    if error.kind() == io::ErrorKind::WouldBlock
                        && start.elapsed() < Duration::from_secs(5) =>
                {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("old-style listener accept: {error}"),
            }
        };
        stream.set_nonblocking(false).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        writeln!(
            reader.get_mut(),
            r#"{{"version":1,"body":{{"type":"joined","session_id":"legacy","member_id":1,"remaining_execution_ms":null,"permit_mode":"inherited"}}}}"#,
        )
        .unwrap();
        line.clear();
        reader.read_line(&mut line).unwrap();
        writeln!(
            reader.get_mut(),
            r#"{{"version":1,"body":{{"type":"released"}}}}"#,
        )
        .unwrap();
    });

    let (client, joined) = SessionClient::join_within(
        &socket,
        token,
        Some(Instant::now() + Duration::from_secs(5)),
        || {
            attempts.fetch_add(1, Ordering::SeqCst);
            Ok(())
        },
    )
    .unwrap();
    assert!(attempts.load(Ordering::SeqCst) >= 2);
    assert_eq!(joined.session_id, "legacy");
    client.release().unwrap();
    server.join().unwrap();
}

#[test]
fn persistent_saturation_fails_within_deadline_with_clear_message() {
    let broker = SessionBroker::bind_with_backlog(
        &scratch_root(),
        &fallback_bases(),
        Some(2),
        PermitMode::Inherited,
        DenyBorrowing,
    )
    .unwrap();
    let path = broker.directory.socket();
    let token = broker.session.token.clone();
    let _held = saturate_backlog(&path);

    let bound = Duration::from_millis(80);
    let error = SessionClient::join_within(&path, &token, Some(Instant::now() + bound), || Ok(()))
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("the outer session's broker was saturated"),
        "{error}"
    );
}

#[test]
fn connect_retry_enforces_expiry_before_attempt_and_bounds_interruptions() {
    use std::cell::Cell;

    let broker = broker(None);
    let path = broker.directory.socket();

    // Virtual-clock verification of exact backoff progression and tighter 80 ms bound:
    // attempts occur at 0, 5, 15, 35, 75 ms; at 75 ms remaining (5 ms) <= backoff (80 ms),
    // so the retry loop stops strictly before the 80 ms deadline without extra attempts.
    let epoch = Instant::now();
    let clock = Cell::new(epoch);
    let mut attempt_offsets_ms = Vec::new();
    let mut sleeps_ms = Vec::new();
    let error = connect_with_retry_clock(
        Some(epoch + Duration::from_millis(80)),
        || Ok(()),
        |_| {
            attempt_offsets_ms.push(clock.get().duration_since(epoch).as_millis());
            Err(io::Error::from(io::ErrorKind::WouldBlock))
        },
        |error| classify_connect_error(&path, error),
        || clock.get(),
        |d| {
            sleeps_ms.push(d.as_millis());
            clock.set(clock.get() + d);
        },
    )
    .unwrap_err();
    assert_eq!(attempt_offsets_ms, vec![0, 5, 15, 35, 75]);
    assert_eq!(sleeps_ms, vec![5, 10, 20, 40]);
    assert!(clock.get() < epoch + Duration::from_millis(80));
    assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
    assert!(
        error
            .to_string()
            .contains("the outer session's broker was saturated"),
        "{error}"
    );

    // Without a caller deadline, retries stop strictly before CONNECT_RETRY_TIMEOUT (2000 ms).
    let clock = Cell::new(epoch);
    let mut last_attempt_ms = 0u128;
    let error = connect_with_retry_clock(
        None,
        || Ok(()),
        |_| {
            last_attempt_ms = clock.get().duration_since(epoch).as_millis();
            Err(io::Error::from(io::ErrorKind::WouldBlock))
        },
        |error| classify_connect_error(&path, error),
        || clock.get(),
        |d| clock.set(clock.get() + d),
    )
    .unwrap_err();
    assert!(last_attempt_ms < CONNECT_RETRY_TIMEOUT.as_millis());
    assert!(last_attempt_ms >= CONNECT_RETRY_TIMEOUT.as_millis() - CONNECT_MAX_BACKOFF.as_millis());
    assert!(
        error
            .to_string()
            .contains("the outer session's broker was saturated"),
        "{error}"
    );

    let mut attempts = 0usize;
    let stream = connect_with_retry_using(
        Some(Instant::now() + Duration::from_secs(2)),
        || Ok(()),
        |bound| {
            attempts += 1;
            if attempts < 3 {
                Err(io::Error::from(io::ErrorKind::WouldBlock))
            } else {
                connect_once(&path, bound)
            }
        },
        |error| classify_connect_error(&path, error),
    )
    .unwrap();
    assert_eq!(attempts, 3);
    drop(stream);

    // Non-saturation errors fail on the first attempt without sleeping.
    let mut attempts = 0usize;
    let error = connect_with_retry_using(
        Some(Instant::now() + Duration::from_secs(2)),
        || Ok(()),
        |_| {
            attempts += 1;
            Err(io::Error::from(io::ErrorKind::PermissionDenied))
        },
        |error| classify_connect_error(&path, error),
    )
    .unwrap_err();
    assert_eq!(attempts, 1);
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);

    // Already-expired deadline refuses before calling connect at all.
    let clock = Cell::new(epoch);
    let mut attempts = 0usize;
    let error = connect_with_retry_clock(
        Some(epoch),
        || Ok(()),
        |_| {
            attempts += 1;
            connect_once(&path, epoch + Duration::from_secs(1))
        },
        |error| classify_connect_error(&path, error),
        || clock.get(),
        |d| clock.set(clock.get() + d),
    )
    .unwrap_err();
    assert_eq!(attempts, 0);
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);

    // A connection that becomes available only after the deadline has expired
    // must never be accepted.
    let clock = Cell::new(epoch);
    let mut attempts = 0usize;
    let error = connect_with_retry_clock(
        Some(epoch + Duration::from_millis(40)),
        || Ok(()),
        |bound| {
            attempts += 1;
            if attempts == 1 {
                clock.set(epoch + Duration::from_millis(50));
                Err(io::Error::from(io::ErrorKind::WouldBlock))
            } else {
                connect_once(&path, bound)
            }
        },
        |error| classify_connect_error(&path, error),
        || clock.get(),
        |d| clock.set(clock.get() + d),
    )
    .unwrap_err();
    assert_eq!(attempts, 1);
    assert!(
        error
            .to_string()
            .contains("the outer session's broker was saturated"),
        "{error}"
    );

    // Repeated Interrupted errors stop as soon as the retry bound expires.
    let clock = Cell::new(epoch);
    let mut interrupt_offsets_ms = Vec::new();
    let error = connect_with_retry_clock(
        Some(epoch + Duration::from_millis(25)),
        || Ok(()),
        |_| {
            interrupt_offsets_ms.push(clock.get().duration_since(epoch).as_millis());
            clock.set(clock.get() + Duration::from_millis(10));
            Err(io::Error::from(io::ErrorKind::Interrupted))
        },
        |error| classify_connect_error(&path, error),
        || clock.get(),
        |d| clock.set(clock.get() + d),
    )
    .unwrap_err();
    assert_eq!(interrupt_offsets_ms, vec![0, 10, 20]);
    assert_eq!(error.kind(), io::ErrorKind::Interrupted);
}

#[test]
fn stale_socket_fails_immediately_without_reporting_saturation() {
    let dir = fixture_dir();
    let socket = dir.socket();

    // Unlocked liveness file left after a closed or crashed broker fails on
    // the first attempt without retrying or claiming saturation.
    let listener = UnixListener::bind(&socket).unwrap();
    drop(listener);
    let lock = open_live_lock(&dir.live_lock()).unwrap();
    drop(lock);
    let mut attempts = 0usize;
    let error = connect_with_retry_using(
        Some(Instant::now() + Duration::from_secs(2)),
        || Ok(()),
        |bound| {
            attempts += 1;
            connect_once(&socket, bound)
        },
        |error| classify_connect_error(&socket, error),
    )
    .unwrap_err();
    assert_eq!(attempts, 1);
    assert_eq!(error.kind(), io::ErrorKind::ConnectionRefused);
    assert!(!error.to_string().contains("saturated"), "{error}");

    let join_err = SessionClient::join(&socket, &"0".repeat(TOKEN_HEX_BYTES)).unwrap_err();
    assert_eq!(join_err.kind(), io::ErrorKind::ConnectionRefused);
    assert!(!join_err.to_string().contains("saturated"), "{join_err}");

    // Without a `live` lock, macOS ECONNREFUSED cannot distinguish a stale
    // socket from an older protocol-v1 saturated broker, so it must not assert
    // unambiguous saturation when retries expire (and Linux still fails at once).
    fs::remove_file(dir.live_lock()).unwrap();
    let err = SessionClient::join_within(
        &socket,
        &"0".repeat(TOKEN_HEX_BYTES),
        Some(Instant::now() + Duration::from_millis(20)),
        || Ok(()),
    )
    .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::ConnectionRefused);
    #[cfg(target_os = "macos")]
    assert!(
        err.to_string()
            .contains("the outer session's broker was saturated or refused the connection"),
        "{err}"
    );
    #[cfg(not(target_os = "macos"))]
    assert!(!err.to_string().contains("saturated"), "{err}");
}

#[test]
fn accept_drains_queued_burst_promptly_on_arm() {
    let mut broker = bound(PermitMode::Inherited, DenyBorrowing);
    let path = broker.directory.socket();
    let token = broker.session.token.clone();

    let mut clients = Vec::new();
    for _ in 0..16 {
        let mut stream = connect_once(&path, Instant::now() + Duration::from_secs(1)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        wire::write(
            &mut stream,
            Request::Join {
                token: token.clone(),
            },
        )
        .unwrap();
        clients.push(stream);
    }

    broker.arm(None).unwrap();
    for stream in &mut clients {
        let mut reader = BufReader::new(stream);
        assert!(matches!(
            wire::read::<Response>(&mut reader).unwrap(),
            Some(Response::Joined(_))
        ));
    }
    assert_eq!(broker.member_count(), 16);
    drop(clients);
    let until = Instant::now() + Duration::from_secs(2);
    while broker.member_count() != 0 {
        assert!(Instant::now() < until, "burst members stayed active");
        thread::sleep(Duration::from_millis(5));
    }
}
