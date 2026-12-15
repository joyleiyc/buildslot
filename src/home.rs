//! The queue is scoped to the login account, independent of repository or agent.
use crate::{daemon, ipc};
use anyhow::{Context, Result, bail, ensure};
use std::{
    env,
    fs::{self, DirBuilder, File},
    io,
    os::unix::{
        fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
};

fn private_dir(path: &Path) -> Result<()> {
    match DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => (),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
        Err(e) => return Err(e).with_context(|| format!("creating {}", path.display())),
    }
    let stat = path.symlink_metadata()?;
    ensure!(
        stat.is_dir()
            && stat.uid() == rustix::process::geteuid().as_raw()
            && stat.mode() & 0o777 == 0o700,
        "{} must be a private directory owned by this user (mode 700)",
        path.display()
    );
    Ok(())
}

pub(crate) fn runtime_dir() -> Result<PathBuf> {
    let home = match env::var_os("BUILDSLOT_HOME") {
        Some(path) => PathBuf::from(path),
        None => PathBuf::from(env::var_os("HOME").context("set HOME or BUILDSLOT_HOME")?)
            .join(".buildslot"),
    };
    ensure!(
        home.is_absolute(),
        "Buildslot requires an absolute home directory"
    );
    private_dir(&home)?;
    let root = home.canonicalize()?.join("run");
    private_dir(&root)?;
    private_dir(&root.join("active"))?;
    Ok(root)
}

pub(crate) fn foreground(root: &Path) -> Result<()> {
    let guard = File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(root.join("foreground.lock"))?;
    guard
        .try_lock()
        .context("another foreground server is running")?;
    let socket = root.join(ipc::SOCKET);
    if socket.try_exists()? {
        let stat = socket.symlink_metadata()?;
        ensure!(
            stat.file_type().is_socket() && stat.uid() == rustix::process::geteuid().as_raw(),
            "refusing to replace {}",
            socket.display()
        );
        match UnixStream::connect(&socket) {
            Ok(_) => bail!(
                "an active Buildslot service already owns {}",
                socket.display()
            ),
            Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => fs::remove_file(&socket)?,
            Err(e) => return Err(e.into()),
        }
    }
    let listener =
        UnixListener::bind(&socket).with_context(|| format!("binding {}", socket.display()))?;
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600))?;
    listener.set_nonblocking(true)?;
    eprintln!("Buildslot listening on {}", socket.display());
    daemon::serve_foreground(root, &listener)
}
