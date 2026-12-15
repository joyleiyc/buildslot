use anyhow::{Context, Result, ensure};
use std::{
    io,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::net::{UnixListener, UnixStream},
    },
    ptr,
};

unsafe extern "C" {
    fn launch_activate_socket(
        name: *const libc::c_char,
        fds: *mut *mut libc::c_int,
        count: *mut usize,
    ) -> libc::c_int;
}

pub(super) fn listener() -> Result<UnixListener> {
    let mut fds = ptr::null_mut();
    let mut len = 0;
    // SAFETY: the C string is terminated and both out-parameters point to live local variables.
    let code =
        unsafe { launch_activate_socket(c"BuildQueue".as_ptr(), &raw mut fds, &raw mut len) };
    if code != 0 {
        return Err(io::Error::from_raw_os_error(code)).context("launchd socket BuildQueue");
    }
    ensure!(!fds.is_null(), "launchd returned no descriptors");
    // SAFETY: launch_activate_socket(3) transfers len open descriptors and a
    // malloc-allocated array. Close every descriptor if the count is wrong.
    let listener = unsafe {
        let mut handles = std::slice::from_raw_parts(fds, len)
            .iter()
            .map(|&fd| OwnedFd::from_raw_fd(fd));
        let first = handles.next();
        handles.for_each(drop);
        libc::free(fds.cast());
        first
    };
    ensure!(len == 1, "expected one launchd socket, received {len}");
    Ok(UnixListener::from(
        listener.context("missing launchd socket")?,
    ))
}

pub(super) fn credentials(stream: &UnixStream) -> Result<(libc::uid_t, libc::pid_t)> {
    let fd = stream.as_raw_fd();
    let (mut uid, mut gid, mut pid) = (0, 0, 0_i32);
    let mut size = libc::socklen_t::try_from(size_of::<libc::pid_t>())?;
    // SAFETY: the connected stream lives across both calls. The BSD credentials and
    // PID buffer have the exact types and sizes required by the Darwin socket API.
    unsafe {
        if libc::getpeereid(fd, &raw mut uid, &raw mut gid) != 0
            || libc::getsockopt(
                fd,
                libc::SOL_LOCAL,
                libc::LOCAL_PEERPID,
                (&raw mut pid).cast(),
                &raw mut size,
            ) != 0
        {
            return Err(io::Error::last_os_error()).context("read build client credentials");
        }
    }
    Ok((uid, pid))
}
