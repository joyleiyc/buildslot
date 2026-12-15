use super::{Config, parse, path};
use crate::pressure::Policy;
use serde_json::json;
use std::{fs, os::unix::fs::symlink, path::PathBuf};

fn workspace() -> (tempfile::TempDir, PathBuf) {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap().join("run");
    (temp, root)
}

#[test]
fn migrates_customized_checkpoint_and_preserves_existing_toml_on_restart() {
    let (ws, root) = workspace();
    let previous = Policy {
        enabled: false,
        max_jobs: 5,
        threads: 1,
        ..Policy::default()
    };
    let mut file = Config::open(&root, &previous).unwrap();
    let name = ws.path().canonicalize().unwrap().join("config.toml");
    assert_eq!(path(&root).unwrap(), name);
    assert_eq!(file.refresh().unwrap(), Some(previous.clone()));
    assert_eq!(file.refresh().unwrap(), None);
    let text = fs::read_to_string(&name).unwrap();
    assert!(text.contains("max_jobs = 5"));
    assert!(text.contains('#'));
    fs::write(&name, text.replace("max_jobs = 5", "max_jobs = 7")).unwrap();
    let mut reopened = Config::open(&root, &previous).unwrap();
    let active = reopened.refresh().unwrap().unwrap();
    assert_eq!(active.max_jobs, 7);
    assert!(!active.enabled);
    assert_eq!(active.threads, 1);
}

#[test]
fn shortcuts_merge_current_edits_and_keep_comments_and_unrelated_formatting() {
    let (_ws, root) = workspace();
    let mut file = Config::open(&root, &Policy::default()).unwrap();
    file.refresh().unwrap();
    let name = path(&root).unwrap();
    fs::write(
        &name,
        "# My settings\nthreads = 2\nmax_jobs   = 3  # concurrency\nreserve_mib = 2_048\n",
    )
    .unwrap();
    let policy = file.update(&json!({"max_jobs":4,"enabled":false})).unwrap();
    let contents = fs::read_to_string(&name).unwrap();
    assert!(contents.contains("max_jobs   = 4  # concurrency"));
    assert!(contents.contains("# My settings\nthreads = 2"));
    assert!(contents.contains("reserve_mib = 2_048"));
    assert_eq!(policy.threads, 2);
    assert!(!policy.enabled);
    assert_eq!(policy, parse(&contents).unwrap());
    assert!(file.update(&json!({"enabled":true})).unwrap().enabled);
    assert_eq!(
        file.update(&serde_json::Value::Null).unwrap(),
        Policy::default()
    );
    assert!(fs::read_to_string(&name).unwrap().contains("# concurrency"));
}

#[test]
fn config_changes_are_atomic_and_do_not_truncate_manual_edits() {
    let (_ws, root) = workspace();
    let mut file = Config::open(&root, &Policy::default()).unwrap();
    let name = path(&root).unwrap();
    let before = fs::read_to_string(&name).unwrap();
    for patch in [
        json!({"max_jobs":0}),
        json!({"unknown":5}),
        json!({"enabled":false,"disk_resume_mib":1}),
        json!({"enabled":1}),
        json!({"threads":u64::MAX}),
    ] {
        assert!(file.update(&patch).is_err(), "{patch}");
        assert_eq!(fs::read_to_string(&name).unwrap(), before);
    }
    fs::write(&name, "max_jobs = 6\n").unwrap();
    assert!(file.persist("enabled = false", Some(&before)).is_err());
    assert_eq!(fs::read_to_string(&name).unwrap(), "max_jobs = 6\n");
}

#[test]
fn config_does_not_follow_a_link_to_another_file() {
    let (ws, root) = workspace();
    let mut file = Config::open(&root, &Policy::default()).unwrap();
    let target = ws.path().join("other.toml");
    fs::write(&target, "enabled = false\n").unwrap();
    fs::remove_file(&file.path).unwrap();
    symlink(&target, &file.path).unwrap();
    assert!(file.refresh().is_err());
    assert!(file.update(&json!({"enabled":true})).is_err());
    assert_eq!(fs::read_to_string(target).unwrap(), "enabled = false\n");
}
