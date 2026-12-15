use super::{IDLE, Mode, Request, Store, checked_boot_id, process_request};
use crate::pressure;
use crate::queue::{Budget, Claim, Owner, Poll, Queue};
use std::{fs, process, time::Duration};

fn claim() -> Claim {
    Claim {
        owner: Owner {
            director: process::id(),
            session: "work".into(),
            actor: "worker".into(),
        },
        call: "a1".into(),
        mib: 1024,
        pid: process::id(),
        digest: "a".repeat(64),
        budget: Budget::Auto,
    }
}

#[test]
fn restart_recovers_original_order_and_reservation_without_replaying_commands() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir(root.join("active")).unwrap();
    let claim = claim();
    let now = pressure::uptime();
    let key = {
        let mut store = Store::open(root).unwrap();
        let mut q = store.load().unwrap();
        let Poll::Pending { key, .. } = q.poll(claim.clone(), now).unwrap() else {
            panic!("need initial pending receipt");
        };
        store.save(&q, now).unwrap();
        assert!(root.join("active/work").exists());
        assert!(Store::open(root).is_err());
        key
    };
    let mut store = Store::open(root).unwrap();
    let mut q = store.load().unwrap();
    let Poll::Pending { key: after, .. } = q.poll(claim.clone(), now + 1.).unwrap() else {
        panic!("restart must not start a build");
    };
    assert_eq!(key, after);
    q.cancel_pending(&key, &claim.owner);
    store.save(&q, now + 2.).unwrap();
    assert!(!root.join("active/work").exists());
    assert!(store.load().unwrap().jobs.is_empty());
}

#[test]
fn lost_owner_does_not_keep_a_stopped_queue_resident() {
    let mut q = Queue::default();
    q.poll(claim(), 0.).unwrap();
    assert!(!Mode::OnDemand.should_exit(&q, 59., IDLE));
    assert!(!Mode::OnDemand.should_exit(&q, 60., Duration::from_secs(59)));
    assert!(Mode::OnDemand.should_exit(&q, 120., Duration::from_secs(60)));
    assert!(!Mode::Foreground.should_exit(&q, 120., Duration::MAX));
}

#[test]
fn invalid_boot_ids_are_rejected() {
    for id in ["", "invalid", "00000000-0000-0000-0000-000000000000"] {
        assert!(checked_boot_id(id.into()).is_err(), "accepted {id:?}");
    }
}

#[test]
fn reboot_discards_stale_reservations_and_preserves_policy() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join("active")).unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let mut queue = Queue::default();
    queue.policy.max_jobs = 8;
    queue.poll(claim(), 1.).unwrap();
    store.save(&queue, 1.).unwrap();
    assert!(!store.load().unwrap().jobs.is_empty());
    store.boot = "different boot".into();
    let restored = store.load().unwrap();
    assert!(restored.jobs.is_empty());
    assert_eq!(restored.policy.max_jobs, 8);
}

#[test]
fn operator_edits_wake_existing_tickets_and_invalid_files_keep_last_good_policy() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap().join("run");
    fs::create_dir_all(root.join("active")).unwrap();
    let mut q = Queue::default();
    let mut file = super::Config::open(&root, &q.policy).unwrap();
    let path = crate::config::path(&root).unwrap();
    let mut error = None;
    let req = claim();
    let Poll::Pending { key, .. } = q.poll(req.clone(), 1.).unwrap() else {
        panic!("expected pending ticket")
    };
    fs::write(&path, "max_jobs = 8\n").unwrap();
    assert!(super::reload_policy(&mut q, &mut file, &mut error, 2.));
    let mut store = Store::open(&root).unwrap();
    store.save(&q, 2.).unwrap();
    for bad in [
        "",
        "# empty",
        "enabled =",
        "enabled = false\nmax_jobs = 0",
        "unknown = 1",
        "threads = 1\nthreads = 2",
    ] {
        fs::write(&path, bad).unwrap();
        assert!(!super::reload_policy(&mut q, &mut file, &mut error, 3.));
        assert!(error.is_some());
        assert!(q.policy.enabled);
        assert_eq!(q.policy.max_jobs, 8);
        assert!(file.update(&serde_json::json!({"threads":4})).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), bad);
    }
    let mut restored = store.load().unwrap();
    let mut file = super::Config::open(&root, &restored.policy).unwrap();
    assert!(!super::reload_policy(
        &mut restored,
        &mut file,
        &mut error,
        4.
    ));
    assert_eq!(restored.policy.max_jobs, 8);
    fs::write(&path, "enabled = false\n").unwrap();
    assert!(super::reload_policy(
        &mut restored,
        &mut file,
        &mut error,
        5.
    ));
    assert!(error.is_none());
    assert!(matches!(restored.poll(req,6.).unwrap(),Poll::Start{key:id,threads:None} if id==key));
}

#[test]
fn malformed_requests_are_rejected_without_touching_queue() {
    let mut q = Queue::default();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap().join("run");
    fs::create_dir(&root).unwrap();
    let mut config = super::Config::open(&root, &q.policy).unwrap();
    let mut dead_owner = claim();
    dead_owner.owner.director = 0;
    let mut missing_identity = claim();
    missing_identity.owner.session.clear();
    let mut bad_digest = claim();
    bad_digest.digest = "x".repeat(64);
    let mut wrong_pid = claim();
    wrong_pid.pid = process::id() + 1;
    for claim in [dead_owner, missing_identity, bad_digest, wrong_pid] {
        let req = Request::Poll { claim };
        assert!(process_request(&mut q, &mut config, req, process::id(), 0.).is_err());
    }
    assert!(q.jobs.is_empty());
}
