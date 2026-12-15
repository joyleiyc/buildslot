use anyhow::{Context, Result, ensure};
use std::{
    env, io,
    os::{
        fd::{AsRawFd, FromRawFd, RawFd},
        unix::net::{UnixListener, UnixStream},
    },
    process,
};

// systemd passes listening descriptors consecutively after stdin, stdout and stderr.
const LISTEN_FD: RawFd = 3;

fn check_activation(pid: &str, count: &str) -> Result<()> {
    ensure!(
        pid.parse::<u32>().ok() == Some(process::id()),
        "systemd LISTEN_PID does not match this process"
    );
    ensure!(
        count == "1",
        "expected one systemd socket, received {count}"
    );
    Ok(())
}

fn socket_option(fd: RawFd, name: libc::c_int) -> Result<libc::c_int> {
    let mut value: libc::c_int = 0;
    let mut len = libc::socklen_t::try_from(size_of_val(&value))?;
    // SAFETY: the option value is a writable integer and len bounds the kernel write.
    if unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            name,
            (&raw mut value).cast(),
            &raw mut len,
        )
    } != 0
    {
        return Err(io::Error::last_os_error()).context("inspect systemd socket");
    }
    Ok(value)
}

fn check_listener(fd: RawFd) -> Result<()> {
    ensure!(
        socket_option(fd, libc::SO_DOMAIN)? == libc::AF_UNIX
            && socket_option(fd, libc::SO_TYPE)? == libc::SOCK_STREAM
            && socket_option(fd, libc::SO_ACCEPTCONN)? == 1,
        "expected a listening Unix stream socket from systemd"
    );
    Ok(())
}

pub(super) fn listener() -> Result<UnixListener> {
    check_activation(
        &env::var("LISTEN_PID").context("missing systemd LISTEN_PID")?,
        &env::var("LISTEN_FDS").context("missing systemd LISTEN_FDS")?,
    )?;
    check_listener(LISTEN_FD)?;
    // SAFETY: both fcntl operations take only integer arguments. An inherited
    // descriptor must have survived exec, so a set flag indicates an already owned fd.
    unsafe {
        let flags = libc::fcntl(LISTEN_FD, libc::F_GETFD);
        if flags < 0 {
            return Err(io::Error::last_os_error()).context("inspect systemd descriptor");
        }
        ensure!(
            flags & libc::FD_CLOEXEC == 0,
            "systemd socket already claimed"
        );
        if libc::fcntl(LISTEN_FD, libc::F_SETFD, flags | libc::FD_CLOEXEC) < 0 {
            return Err(io::Error::last_os_error()).context("set close-on-exec on systemd socket");
        }
    }
    // SAFETY: systemd transferred this open listener to this process. We take
    // ownership once, during startup before spawning any scheduler threads.
    Ok(unsafe { UnixListener::from_raw_fd(LISTEN_FD) })
}

pub(super) fn credentials(stream: &UnixStream) -> Result<(libc::uid_t, libc::pid_t)> {
    let mut peer = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let size = libc::socklen_t::try_from(size_of_val(&peer))?;
    let mut len = size;
    // SAFETY: the stream remains open, and peer is a writable ucred of exactly len bytes.
    if unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut peer).cast(),
            &raw mut len,
        )
    } != 0
    {
        return Err(io::Error::last_os_error()).context("read build client credentials");
    }
    ensure!(len == size, "incomplete local peer credentials");
    Ok((peer.uid, peer.pid))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixDatagram;

    #[test]
    fn activation_requires_one_socket_for_this_process() {
        let pid = process::id().to_string();
        check_activation(&pid, "1").unwrap();
        assert!(check_activation("0", "1").is_err());
        assert!(check_activation("invalid", "1").is_err());
        for count in ["", "0", "2", "invalid"] {
            assert!(check_activation(&pid, count).is_err());
        }
    }

    #[test]
    fn activation_rejects_datagrams_connected_streams_and_regular_files() {
        let dir = tempfile::tempdir().unwrap();
        let listener = UnixListener::bind(dir.path().join("socket")).unwrap();
        check_listener(listener.as_raw_fd()).unwrap();
        let (connected, _peer) = UnixStream::pair().unwrap();
        assert!(check_listener(connected.as_raw_fd()).is_err());
        let datagram = UnixDatagram::unbound().unwrap();
        assert!(check_listener(datagram.as_raw_fd()).is_err());
        let file = tempfile::tempfile().unwrap();
        assert!(check_listener(file.as_raw_fd()).is_err());
    }
}
