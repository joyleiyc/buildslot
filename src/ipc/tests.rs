use super::*;
use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    process, thread,
};

#[test]
fn peer_must_have_our_uid_and_a_positive_pid() {
    let uid = rustix::process::geteuid().as_raw();
    assert!(validate_peer(uid ^ 1, 1).is_err());
    assert!(validate_peer(uid, 0).is_err());
    assert!(validate_peer(uid, -1).is_err());
}

#[test]
fn activation_requires_a_private_socket_and_rejects_symlinks() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(SOCKET);
    let _listener = UnixListener::bind(&path).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    validate_endpoint(&path).unwrap();
    let link = dir.path().join("link");
    symlink(&path, &link).unwrap();
    assert!(validate_endpoint(&link).is_err());
    fs::set_permissions(&path, fs::Permissions::from_mode(0o660)).unwrap();
    assert!(validate_endpoint(&path).is_err());
    let file = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
    assert!(validate_endpoint(file.path()).is_err());
}

#[test]
fn only_transient_startup_failures_are_retried_within_the_deadline() {
    use io::ErrorKind::{ConnectionRefused, NotFound, PermissionDenied};
    for kind in [ConnectionRefused, NotFound] {
        assert!(retry_connect(kind, Duration::ZERO));
        assert!(!retry_connect(kind, Duration::from_millis(1200)));
    }
    assert!(!retry_connect(PermissionDenied, Duration::ZERO));
}

#[test]
fn losing_a_reply_does_not_replay_the_request() {
    let dir = tempfile::tempdir().unwrap();
    let listener = UnixListener::bind(dir.path().join(SOCKET)).unwrap();
    thread::scope(|scope| {
        let client = scope.spawn(|| call(dir.path(), &Request::Probe));
        let (stream, _) = listener.accept().unwrap();
        let (message, pid) = request(&stream).unwrap();
        assert!(matches!(message, Request::Probe));
        assert_eq!(pid, process::id());
        drop(stream);
        assert!(client.join().unwrap().is_err());
    });
    listener.set_nonblocking(true).unwrap();
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
}
