use super::*;
use std::cell::Cell;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use tempfile::TempDir;

const JOB: &str = concat!("1a1a1a1a", "1a1a1a1a", "1a1a1a1a", "1a1a1a1a");
const OTHER: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

struct Sandbox {
    base: TempDir,
    root: PathBuf,
    outside: PathBuf,
}

impl Sandbox {
    fn new() -> Result<Self> {
        let base = tempfile::tempdir()?;
        let root = base.path().join("build-gate");
        let outside = base.path().join("unrelated");
        fs::create_dir(&outside)?;
        fs::write(outside.join("keep"), "valuable")?;
        Ok(Self {
            base,
            root,
            outside,
        })
    }

    fn sweep(&self) -> Vec<String> {
        reclaim(&self.root, &HashSet::new(), expired())
    }
}

fn expired() -> SystemTime {
    SystemTime::now() + Duration::from_secs(7200)
}

#[test]
fn retire_removes_only_private_payload() -> Result<()> {
    let setup = Sandbox::new()?;
    let work = create(&setup.root, JOB)?;
    let scratch = setup.root.join("scratch");
    assert_eq!(work.metadata()?.mode() & 0o777, 0o700);
    assert_eq!(scratch.metadata()?.mode() & 0o777, 0o700);
    let registration = scratch.join(format!(".{JOB}"));
    let marker = work.join(".build-gate-owner");
    assert_eq!(marker.metadata()?.nlink(), 2);
    assert_eq!(marker.metadata()?.ino(), registration.metadata()?.ino());
    let mut expected = format!("build-gate-v1 {JOB}");
    for path in [&setup.root, &scratch, &work, &marker] {
        use std::fmt::Write;
        let info = path.metadata()?;
        write!(expected, " {}:{}", info.dev(), info.ino())?;
    }
    assert_eq!(fs::read_to_string(registration)?, expected);
    let nested = work.join("build");
    fs::create_dir(&nested)?;
    fs::write(nested.join("object"), b"output")?;
    symlink(&setup.outside, nested.join("link"))?;
    symlink(setup.base.path().join("missing"), work.join("dangling"))?;
    retire(&setup.root, JOB);
    assert!(!work.try_exists()?);
    assert!(scratch.read_dir()?.next().is_none());
    assert_eq!(fs::read_to_string(setup.outside.join("keep"))?, "valuable");
    Ok(())
}

#[test]
fn reclaim_requires_registration_expiry_and_inactivity() -> Result<()> {
    let setup = Sandbox::new()?;
    let work = create(&setup.root, JOB)?;
    let active = "a".repeat(32);
    let running = create(&setup.root, &active)?;
    let active = HashSet::from([active]);
    let scratch = setup.root.join("scratch");
    let unknown = scratch.join(OTHER);
    fs::DirBuilder::new().mode(0o700).create(&unknown)?;
    fs::write(unknown.join("keep"), b"")?;
    let marker = scratch.join(format!(".{JOB}")).metadata()?;
    let registered =
        UNIX_EPOCH + Duration::new(marker.ctime().try_into()?, marker.ctime_nsec().try_into()?);
    let sweep = |seconds| {
        reclaim(
            &setup.root,
            &active,
            registered + Duration::from_secs(seconds),
        )
    };
    assert_eq!(sweep(3599), Vec::<String>::new());
    assert!(work.is_dir());
    assert_eq!(sweep(3600), [JOB]);
    assert!(!work.try_exists()?);
    assert_eq!(
        reclaim(&setup.root, &active, expired()),
        Vec::<String>::new()
    );
    assert!(running.is_dir());
    assert!(unknown.join("keep").is_file());
    Ok(())
}

#[test]
fn rejects_invalid_or_duplicate_job() -> Result<()> {
    let setup = Sandbox::new()?;
    for job in [
        "",
        "../unrelated",
        &"a".repeat(31),
        &"a".repeat(33),
        &"A".repeat(32),
        &"z".repeat(32),
    ] {
        assert_eq!(
            create(&setup.root, job).unwrap_err().to_string(),
            "invalid build job id",
            "{job:?}"
        );
    }
    let work = create(&setup.root, JOB)?;
    fs::write(work.join("keep"), b"")?;
    let duplicate = create(&setup.root, JOB).unwrap_err();
    assert_eq!(duplicate.downcast_ref::<Errno>(), Some(&Errno::EXIST));
    assert!(work.join("keep").is_file());
    Ok(())
}

#[test]
fn refuses_symlinks_at_gate_scratch_and_job() -> Result<()> {
    let setup = Sandbox::new()?;
    let work = create(&setup.root, JOB)?;
    fs::write(work.join("keep"), b"")?;
    let moved = setup.base.path().join("moved");
    for path in [&setup.root, &setup.root.join("scratch"), &work] {
        fs::rename(path, &moved)?;
        symlink(&moved, path)?;
        retire(&setup.root, JOB);
        assert_eq!(setup.sweep(), Vec::<String>::new());
        assert!(work.join("keep").is_file());
        assert!(path.is_symlink());
        fs::remove_file(path)?;
        fs::rename(&moved, path)?;
    }
    Ok(())
}

#[test]
fn moving_marker_to_replacement_does_not_transfer_ownership() -> Result<()> {
    let setup = Sandbox::new()?;
    let work = create(&setup.root, JOB)?;
    let stolen = setup.base.path().join("stolen");
    fs::rename(&work, &stolen)?;
    fs::DirBuilder::new().mode(0o700).create(&work)?;
    fs::write(work.join("keep"), b"")?;
    fs::rename(stolen.join(MARKER), work.join(MARKER))?;
    assert_eq!(setup.sweep(), Vec::<String>::new());
    assert!(work.join("keep").is_file());
    Ok(())
}

#[test]
fn registration_bound_to_gate() -> Result<()> {
    let setup = Sandbox::new()?;
    let work = create(&setup.root, JOB)?;
    fs::write(work.join("keep"), b"")?;
    let other = setup.base.path().join("other");
    fs::DirBuilder::new().mode(0o700).create(&other)?;
    fs::rename(setup.root.join("scratch"), other.join("scratch"))?;
    assert_eq!(
        reclaim(&other, &HashSet::new(), expired()),
        Vec::<String>::new()
    );
    assert!(other.join("scratch").join(JOB).join("keep").is_file());
    Ok(())
}

#[test]
fn tampered_registration_and_shared_directory_are_skipped() -> Result<()> {
    let setup = Sandbox::new()?;
    let work = create(&setup.root, JOB)?;
    fs::write(work.join("keep"), b"")?;
    fs::write(
        setup.root.join("scratch").join(format!(".{JOB}")),
        b"corrupt",
    )?;
    let shared = create(&setup.root, OTHER)?;
    fs::set_permissions(&shared, fs::Permissions::from_mode(0o755))?;
    assert_eq!(setup.sweep(), Vec::<String>::new());
    assert!(work.join("keep").is_file());
    assert!(shared.is_dir());
    Ok(())
}

// Run once between enumeration and deletion, isolated from other test threads.
type Hook = Box<dyn FnOnce() -> Result<()>>;
thread_local! {
    static BEFORE_UNLINK: Cell<Option<Hook>> = const { Cell::new(None) };
}

pub(super) fn before_unlink() -> Result<()> {
    if let Some(hook) = BEFORE_UNLINK.take() {
        hook()?;
    }
    Ok(())
}

#[test]
fn interrupted_removal_is_recoverable() -> Result<()> {
    let setup = Sandbox::new()?;
    let work = create(&setup.root, JOB)?;
    fs::write(work.join("object"), b"")?;
    BEFORE_UNLINK.set(Some(Box::new(|| Err(Errno::ACCESS.into()))));
    retire(&setup.root, JOB);
    assert!(work.join("object").is_file());
    assert_eq!(setup.sweep(), [JOB]);
    assert!(!work.try_exists()?);
    Ok(())
}

#[test]
fn job_replaced_during_walk_is_left_alone() -> Result<()> {
    let setup = Sandbox::new()?;
    let work = create(&setup.root, JOB)?;
    let stolen = setup.base.path().join("stolen");
    fs::create_dir(work.join("nested"))?;
    fs::write(work.join("nested/keep"), b"")?;
    let original = work.clone();
    let target = setup.outside.clone();
    let moved = stolen.clone();
    BEFORE_UNLINK.set(Some(Box::new(move || {
        fs::rename(&original, moved)?;
        symlink(target, original)?;
        Ok(())
    })));
    assert_eq!(setup.sweep(), Vec::<String>::new());
    assert!(stolen.join("nested/keep").is_file());
    assert_eq!(fs::read_to_string(setup.outside.join("keep"))?, "valuable");
    assert!(work.is_symlink());
    Ok(())
}
