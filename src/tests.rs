use super::{Options, identity, patch};
use serde_json::json;
use std::ffi::OsString;

#[test]
fn argv_and_budget_are_part_of_ticket_identity() {
    let a = Options::parse(
        ["--mib", "2048", "--", "go", "test", "-run", "two words"]
            .map(OsString::from)
            .to_vec(),
    )
    .unwrap();
    let b = Options::parse(
        ["--", "go", "test", "-run", "two", "words"]
            .map(OsString::from)
            .to_vec(),
    )
    .unwrap();
    assert_eq!(a.command.last().unwrap(), "two words");
    assert_ne!(
        identity(&a.command, a.mib).unwrap(),
        identity(&b.command, b.mib).unwrap()
    );
    assert_ne!(
        identity(&a.command, None).unwrap(),
        identity(&a.command, a.mib).unwrap()
    );
    assert!(Options::parse(["--mib", "0", "--", "make"].map(OsString::from).to_vec()).is_err());
    assert!(Options::parse(vec!["make".into()]).is_err());
}

#[test]
fn multi_field_updates_do_not_partially_accept_malformed_values() {
    assert_eq!(
        patch(&["max_jobs=3".into(), "cpu_percent=92".into()]).unwrap(),
        json!({"max_jobs":3,"cpu_percent":92})
    );
    assert!(patch(&["max_jobs=2".into(), "invalid".into()]).is_err());
    assert!(patch(&["max_jobs=1".into(), "max_jobs=2".into()]).is_err());
}
