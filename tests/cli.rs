use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::process::Command;

const CLI: &str = env!("CARGO_BIN_EXE_buildslot");

#[test]
fn command_help_and_version_do_not_create_state() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("new home");
    for (flag, expected) in [
        ("--help", "buildslot run"),
        ("--version", env!("CARGO_PKG_VERSION")),
    ] {
        let output = Command::new(CLI)
            .arg(flag)
            .env("BUILDSLOT_HOME", &state)
            .output()
            .unwrap();
        assert!(output.status.success());
        assert!(String::from_utf8(output.stdout).unwrap().contains(expected));
        assert!(!state.exists());
    }
}

#[test]
fn two_repositories_share_a_private_home() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().canonicalize().unwrap().join("shared");
    for relative in ["one", "two"] {
        let cwd = dir.path().join(relative);
        fs::create_dir(&cwd).unwrap();
        let result = Command::new(CLI)
            .args(["config", "path"])
            .env("BUILDSLOT_HOME", &state)
            .current_dir(cwd)
            .output()
            .unwrap();
        assert!(result.status.success());
        assert_eq!(
            String::from_utf8(result.stdout).unwrap().trim(),
            state.join("config.toml").to_str().unwrap()
        );
    }
    assert_eq!(
        state.join("run").metadata().unwrap().permissions().mode() & 0o777,
        0o700
    );
}

#[test]
fn linked_or_public_state_is_rejected_without_modifying_it() {
    let dir = tempfile::tempdir().unwrap();
    let public = dir.path().join("unrelated");
    let link = dir.path().join("link");
    fs::create_dir(&public).unwrap();
    fs::set_permissions(&public, fs::Permissions::from_mode(0o755)).unwrap();
    symlink(&public, &link).unwrap();
    for path in [public.clone(), link] {
        let output = Command::new(CLI)
            .arg("status")
            .env("BUILDSLOT_HOME", path)
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(!public.join("run").exists());
    }
}
