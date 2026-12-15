//! Disposable build directories registered by two hard links to one owner record.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs::{DirBuilder, File};
use std::io::{Read, Write};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use std::vec::IntoIter;

use anyhow::{Result, ensure};
use rustix::fs::{self, AtFlags, CWD, Dir, DirEntry, FileType, Mode, OFlags, Stat};
use rustix::io::Errno;
use rustix::process::geteuid;

#[cfg(test)]
mod tests;

const MARKER: &str = ".build-gate-owner";
const EXPIRY: Duration = Duration::from_secs(3600);
const NO_FOLLOW: OFlags = OFlags::NOFOLLOW.union(OFlags::CLOEXEC);

fn valid_job(job: &str) -> bool {
    job.len() == 32 && job.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Exclusively register a private TMPDIR before handing it to the build.
///
/// Returns an error on an invalid or duplicate ID, unsafe directory, or I/O failure.
pub(crate) fn create(root: &Path, job: &str) -> Result<PathBuf> {
    ensure!(valid_job(job), "invalid build job id");
    DirBuilder::new().recursive(true).mode(0o700).create(root)?;
    let gate = Gate::open(root, true)?;
    fs::mkdirat(&gate.scratch.fd, job, Mode::RWXU)?;
    let work = Directory::open(Some(&gate.scratch), Path::new(job), 0o077)?;
    let mut marker = File::from(fs::openat(
        &work.fd,
        MARKER,
        NO_FOLLOW | OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL,
        Mode::RUSR | Mode::WUSR,
    )?);
    let info = fs::fstat(&marker)?;
    marker.write_all(&gate.record(job, &work, &info)?)?;
    let registration = format!(".{job}");
    fs::linkat(
        &work.fd,
        MARKER,
        &gate.scratch.fd,
        registration.as_str(),
        AtFlags::empty(),
    )?;
    gate.check(&[], &work)?;
    check_entry(&gate.scratch.fd, Path::new(&registration), &info)?;
    check_entry(&work.fd, Path::new(MARKER), &info)?;
    Ok(root.join("scratch").join(job))
}

/// Best-effort immediate cleanup after the scheduler observes the job exit.
pub(crate) fn retire(root: &Path, job: &str) {
    if valid_job(job)
        && let Ok(gate) = Gate::open(root, false)
    {
        let _ = gate.remove(job, None);
    }
}

/// Return only expired jobs outside the active snapshot whose payloads were removed.
pub(crate) fn reclaim(root: &Path, active: &HashSet<String>, now: SystemTime) -> Vec<String> {
    let Ok(gate) = Gate::open(root, false) else {
        return Vec::new();
    };
    let Ok(entries) = gate.scratch.entries() else {
        return Vec::new();
    };
    entries
        .filter_map(|entry| {
            let job = entry.file_name().to_str().ok()?;
            if !valid_job(job) || active.contains(job) {
                return None;
            }
            gate.remove(job, Some(now)).ok()?.then(|| job.to_owned())
        })
        .collect()
}

fn same(actual: &Stat, expected: &Stat) -> Result<()> {
    ensure!(
        actual.st_dev == expected.st_dev && actual.st_ino == expected.st_ino,
        "scratch entry changed"
    );
    Ok(())
}

fn check_entry(parent: impl AsFd, name: &Path, expected: &Stat) -> Result<()> {
    same(
        &fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)?,
        expected,
    )
}

struct Directory {
    name: PathBuf,
    fd: OwnedFd,
    info: Stat,
}

impl Directory {
    fn open(parent: Option<&Self>, name: &Path, forbidden: fs::RawMode) -> Result<Self> {
        let base: BorrowedFd<'_> = parent.map_or(CWD, |dir| dir.fd.as_fd());
        let fd = fs::openat(
            base,
            name,
            NO_FOLLOW | OFlags::RDONLY | OFlags::DIRECTORY,
            Mode::empty(),
        )?;
        let info = fs::fstat(&fd)?;
        ensure!(
            info.st_uid == geteuid().as_raw() && info.st_mode & forbidden == 0,
            "unsafe scratch directory ownership or permissions"
        );
        if let Some(parent) = parent {
            ensure!(
                info.st_dev == parent.info.st_dev,
                "refusing to cross a filesystem boundary"
            );
        }
        check_entry(base, name, &info)?;
        Ok(Self {
            name: name.to_owned(),
            fd,
            info,
        })
    }

    // Snapshot before unlinking so that modifying a directory cannot skip entries.
    fn entries(&self) -> Result<IntoIter<DirEntry>> {
        let entries = Dir::read_from(&self.fd)?.collect::<rustix::io::Result<Vec<_>>>()?;
        Ok(entries.into_iter())
    }
}

struct Gate {
    root: Directory,
    scratch: Directory,
}

struct Frame {
    dir: Directory,
    entries: IntoIter<DirEntry>,
}

impl Gate {
    fn open(root: &Path, initialize: bool) -> Result<Self> {
        let root = Directory::open(None, root, 0o022)?;
        if initialize {
            match fs::mkdirat(&root.fd, "scratch", Mode::RWXU) {
                Ok(()) | Err(Errno::EXIST) => {}
                Err(err) => return Err(err.into()),
            }
        }
        let scratch = Directory::open(Some(&root), Path::new("scratch"), 0o077)?;
        Ok(Self { root, scratch })
    }

    fn record(&self, job: &str, work: &Directory, marker: &Stat) -> Result<Vec<u8>> {
        let mut record = Vec::with_capacity(160);
        write!(record, "build-gate-v1 {job}")?;
        for info in [&self.root.info, &self.scratch.info, &work.info, marker] {
            write!(record, " {}:{}", info.st_dev, info.st_ino)?;
        }
        Ok(record)
    }

    fn check_gate(&self) -> Result<()> {
        check_entry(CWD, &self.root.name, &self.root.info)?;
        check_entry(&self.root.fd, &self.scratch.name, &self.scratch.info)
    }

    // An open descriptor can survive a rename outside the gate. Check the entire
    // chain from the configured root before each destructive operation.
    fn check(&self, parents: &[Frame], current: &Directory) -> Result<()> {
        self.check_gate()?;
        let mut parent = &self.scratch;
        for frame in parents {
            check_entry(&parent.fd, &frame.dir.name, &frame.dir.info)?;
            parent = &frame.dir;
        }
        check_entry(&parent.fd, &current.name, &current.info)
    }

    fn remove(&self, job: &str, now: Option<SystemTime>) -> Result<bool> {
        let registration = format!(".{job}");
        let registration = Path::new(&registration);
        let info = fs::statat(&self.scratch.fd, registration, AtFlags::SYMLINK_NOFOLLOW)?;
        ensure!(
            FileType::from_raw_mode(info.st_mode) == FileType::RegularFile
                && info.st_nlink == 2
                && info.st_uid == geteuid().as_raw()
                && !Mode::from_raw_mode(info.st_mode).intersects(Mode::RWXG | Mode::RWXO),
            "unsafe scratch registration"
        );
        if let Some(now) = now {
            // Linking sets ctime. Backdating mtime cannot make a job eligible.
            let registered =
                Duration::new(info.st_ctime.try_into()?, info.st_ctime_nsec.try_into()?);
            if now.duration_since(UNIX_EPOCH)? < registered + EXPIRY {
                return Ok(false);
            }
        }
        let work = Directory::open(Some(&self.scratch), Path::new(job), 0o077)?;
        check_entry(&work.fd, Path::new(MARKER), &info)?;
        let marker = File::from(fs::openat(
            &self.scratch.fd,
            registration,
            NO_FOLLOW | OFlags::RDONLY | OFlags::NONBLOCK,
            Mode::empty(),
        )?);
        same(&fs::fstat(&marker)?, &info)?;
        let expected = self.record(job, &work, &info)?;
        let limit = expected.len() + 1;
        let mut contents = Vec::with_capacity(limit);
        (&marker).take(limit as u64).read_to_end(&mut contents)?;
        ensure!(contents == expected, "invalid scratch registration");

        self.check(&[], &work)?;
        let work = self.empty(work)?;
        check_entry(&self.scratch.fd, registration, &info)?;
        check_entry(&work.fd, Path::new(MARKER), &info)?;
        fs::unlinkat(&work.fd, MARKER, AtFlags::empty())?;
        self.check(&[], &work)?;
        fs::unlinkat(&self.scratch.fd, job, AtFlags::REMOVEDIR)?;
        // A lone registration is inert. Count the removal even if it stays behind.
        if self.check_gate().is_ok() && check_entry(&self.scratch.fd, registration, &info).is_ok() {
            let _ = fs::unlinkat(&self.scratch.fd, registration, AtFlags::empty());
        }
        Ok(true)
    }

    // Use an explicit stack for arbitrarily deep build trees. Leave the marker
    // until every payload entry is gone so a later sweep can resume on error.
    fn empty(&self, mut dir: Directory) -> Result<Directory> {
        let mut parents = Vec::new();
        let mut entries = dir.entries()?;
        loop {
            let Some(entry) = entries.next() else {
                self.check(&parents, &dir)?;
                let Some(frame) = parents.pop() else {
                    return Ok(dir);
                };
                fs::unlinkat(&frame.dir.fd, &dir.name, AtFlags::REMOVEDIR)?;
                dir = frame.dir;
                entries = frame.entries;
                continue;
            };
            let name = Path::new(OsStr::from_bytes(entry.file_name().to_bytes()));
            if name == Path::new(".")
                || name == Path::new("..")
                || (parents.is_empty() && name == Path::new(MARKER))
            {
                continue;
            }
            let info = fs::statat(&dir.fd, name, AtFlags::SYMLINK_NOFOLLOW)?;
            ensure!(
                info.st_dev == dir.info.st_dev && info.st_uid == geteuid().as_raw(),
                "foreign entry in build scratch"
            );
            if FileType::from_raw_mode(info.st_mode) == FileType::Directory {
                let child = Directory::open(Some(&dir), name, 0)?;
                same(&child.info, &info)?;
                parents.push(Frame { dir, entries });
                dir = child;
                entries = dir.entries()?;
            } else {
                #[cfg(test)]
                tests::before_unlink()?;
                self.check(&parents, &dir)?;
                check_entry(&dir.fd, name, &info)?;
                fs::unlinkat(&dir.fd, name, AtFlags::empty())?;
            }
        }
    }
}
