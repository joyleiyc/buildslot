use crate::queue::{Claim, Owner, Poll};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    io::{self, BufRead, BufReader, Read, Write},
    os::unix::{
        fs::{FileTypeExt, MetadataExt},
        net::{UnixListener, UnixStream},
    },
    path::Path,
    time::Duration,
};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
use linux as platform;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
use macos as platform;

#[cfg(test)]
mod tests;

pub(crate) const SOCKET: &str = "queue.sock";
const FRAME_LIMIT: u64 = 8192;

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "lowercase")]
pub(crate) enum Request {
    Poll { claim: Claim },
    Started { key: String, pgid: u32 },
    Finish { key: String, peak: Option<u64> },
    ReadConfig,
    Configure { patch: serde_json::Value },
    Stop { key: String, session: String },
    Beat { owner: Owner },
    Cancel { key: String, owner: Owner },
    Probe,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) enum Reply {
    Ack,
    Ticket(Poll),
    Config(crate::pressure::Policy),
    Stopped(String),
    Error(String),
}

pub(crate) fn activated(root: &Path) -> Result<UnixListener> {
    let listener = platform::listener()?;
    let path = root.join(SOCKET);
    // launchd can rename a staged socket, leaving its original address in getsockname.
    #[cfg(target_os = "linux")]
    ensure!(
        listener.local_addr()?.as_pathname() == Some(path.as_path()),
        "systemd socket does not match {}",
        path.display()
    );
    validate_endpoint(&path)?;
    listener.set_nonblocking(true)?;
    Ok(listener)
}

fn validate_endpoint(path: &Path) -> Result<()> {
    let endpoint = path.symlink_metadata()?;
    ensure!(
        endpoint.file_type().is_socket()
            && endpoint.uid() == rustix::process::geteuid().as_raw()
            && endpoint.mode() & 0o777 == 0o600,
        "unsafe socket endpoint at {}",
        path.display()
    );
    Ok(())
}

pub(crate) fn peer(stream: &UnixStream) -> Result<u32> {
    let (uid, pid) = platform::credentials(stream)?;
    validate_peer(uid, pid)
}

fn validate_peer(uid: libc::uid_t, pid: libc::pid_t) -> Result<u32> {
    ensure!(
        uid == rustix::process::geteuid().as_raw() && pid > 0,
        "invalid local peer"
    );
    Ok(u32::try_from(pid)?)
}

fn send(stream: &mut UnixStream, value: &impl Serialize) -> Result<()> {
    let mut bytes = serde_json::to_vec(value)?;
    ensure!(
        u64::try_from(bytes.len())? < FRAME_LIMIT,
        "build message too large"
    );
    bytes.push(b'\n');
    stream.write_all(&bytes)?;
    Ok(())
}

fn receive<T: DeserializeOwned>(stream: &UnixStream) -> Result<T> {
    let mut bytes = Vec::new();
    BufReader::new(stream.take(FRAME_LIMIT)).read_until(b'\n', &mut bytes)?;
    ensure!(bytes.last() == Some(&b'\n'), "incomplete build message");
    Ok(serde_json::from_slice(&bytes)?)
}

fn retry_connect(kind: io::ErrorKind, elapsed: Duration) -> bool {
    matches!(
        kind,
        io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound
    ) && elapsed < Duration::from_millis(1200)
}

pub(crate) fn call(root: &Path, request: &Request) -> Result<Reply> {
    // A socket can briefly exist before the service starts listening.
    // Retry only connect, never a write or an ambiguous operation.
    let endpoint = root.join(SOCKET);
    let start = std::time::Instant::now();
    let mut stream = loop {
        match UnixStream::connect(&endpoint) {
            Ok(stream) => break stream,
            Err(e) if retry_connect(e.kind(), start.elapsed()) => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => {
                return Err(e).with_context(|| {
                    format!("cannot connect to the scheduler at {}", endpoint.display())
                });
            }
        }
    };
    let timeout = Some(Duration::from_secs(5));
    stream.set_read_timeout(timeout)?;
    stream.set_write_timeout(timeout)?;
    send(&mut stream, request)?;
    match receive(&stream)? {
        Reply::Error(message) => anyhow::bail!("{message}"),
        reply => Ok(reply),
    }
}

pub(crate) fn request(stream: &UnixStream) -> Result<(Request, u32)> {
    stream.set_nonblocking(false)?;
    let pid = peer(stream)?;
    let timeout = Some(Duration::from_millis(200));
    stream.set_read_timeout(timeout)?;
    stream.set_write_timeout(timeout)?;
    Ok((receive(stream)?, pid))
}

pub(crate) fn respond(stream: &mut UnixStream, reply: &Reply) -> Result<()> {
    send(stream, reply)
}
