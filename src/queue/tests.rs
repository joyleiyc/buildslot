use super::{Budget, Claim, Owner, Phase, Poll, Queue, Reason};
use crate::pressure::{Policy, Pressure, Sample};
use std::process;

fn sample(mono: f64) -> Sample {
    Sample {
        total_mib: 16384,
        available_mib: 8192,
        cores: 10,
        disk_mib: 20000,
        cpu_busy: 1000 + std::time::Duration::from_secs_f64(95.0 * mono).as_secs(),
        cpu_total: 2000 + std::time::Duration::from_secs_f64(100.0 * mono).as_secs(),
        mono,
        pressure: Pressure::Normal,
    }
}

fn claim(owner: &str, mib: u64) -> Claim {
    Claim {
        owner: Owner {
            session: owner.into(),
            actor: "task".into(),
            director: process::id(),
        },
        digest: format!("{owner:0>64}"),
        call: "poll".into(),
        mib,
        budget: Budget::Auto,
        pid: process::id(),
    }
}

fn enqueue(q: &mut Queue, name: &str, mib: u64) -> String {
    let Poll::Pending { key, .. } = q.poll(claim(name, mib), 0.0).unwrap() else {
        panic!("first poll must queue")
    };
    key
}

#[test]
fn unlimited_wakes_all_and_reenabling_counts_existing_builds() {
    let mut q = Queue::default();
    for owner in ["a", "b", "c"] {
        enqueue(&mut q, owner, 3072);
    }
    q.step(Sample {
        pressure: Pressure::Critical,
        disk_mib: 1024,
        ..sample(1.)
    });
    assert!(q.jobs.iter().all(|job| matches!(job.phase, Phase::Queued)));
    q.apply_policy(
        Policy {
            enabled: false,
            ..Policy::default()
        },
        2.,
    );
    assert!(
        q.jobs
            .iter()
            .all(|job| matches!(job.phase, Phase::Granted { .. }))
    );
    q.sample = None;
    for name in ["a", "b", "c", "d"] {
        assert!(matches!(
            q.poll(claim(name, 3072), 3.).unwrap(),
            Poll::Start { threads: None, .. }
        ));
    }
    q.apply_policy(
        Policy {
            max_jobs: 1,
            ..Policy::default()
        },
        4.,
    );
    enqueue(&mut q, "e", 1024);
    q.step(sample(5.));
    assert!(matches!(q.jobs[4].phase, Phase::Queued));
    assert!(
        q.jobs[..4]
            .iter()
            .all(|job| matches!(job.phase, Phase::Running { .. }))
    );
}

#[test]
fn previous_peaks_raise_estimates() {
    let mut q = Queue::default();
    let key = enqueue(&mut q, "a", 1024);
    q.step(sample(1.));
    q.poll(claim("a", 1024), 1.).unwrap();
    q.finish(&key, process::id(), |_| false, Some(2420));
    enqueue(&mut q, "a", 1024);
    assert!(q.jobs[0].mib >= 2420);
    let mut explicit = claim("b", 1400);
    explicit.budget = Budget::Explicit;
    q.poll(explicit, 2.).unwrap();
    assert_eq!(q.jobs[1].mib, 1400);
}

#[test]
fn only_the_owner_can_cancel_running_work_and_slots_remain_reserved_until_exit() {
    let mut q = Queue::default();
    let key = enqueue(&mut q, "a", 1024);
    q.step(sample(1.));
    q.poll(claim("a", 1024), 1.).unwrap();
    assert!(q.request_cancel(&key, "b").is_err());
    assert_eq!(q.request_cancel(&key, "a").unwrap(), "cancelling");
    assert!(q.jobs[0].cancelling);
    q.finish(&key, process::id() + 1, |_| false, None);
    assert_eq!(q.jobs.len(), 1);
    q.finish(&key, process::id(), |_| false, None);
    assert!(q.jobs.is_empty());
    for ready in [false, true] {
        let key = enqueue(&mut q, "a", 1024);
        if ready {
            q.step(sample(5.));
        }
        assert!(q.request_cancel(&key, "b").is_err());
        assert_eq!(q.request_cancel(&key, "a").unwrap(), "cancelled");
        assert!(q.jobs.is_empty());
    }
}

fn grant_time(q: &Queue, id: &str) -> Option<u32> {
    q.jobs
        .iter()
        .find(|j| j.key == id)
        .and_then(|job| job.phase.threads())
}

#[test]
fn two_light_checks_can_pass_a_waiting_build_across_directors() {
    let mut q = Queue::default();
    let big = enqueue(&mut q, "a", 3072);
    let mut others = Vec::new();
    for name in ["b", "c", "d"] {
        others.push(enqueue(&mut q, name, 1024));
    }
    for t in [0., 2.] {
        q.step(Sample {
            pressure: Pressure::Warning,
            available_mib: 4400,
            ..sample(t)
        });
    }
    assert_eq!(grant_time(&q, &big), None);
    assert_eq!(grant_time(&q, &others[0]), Some(2));
    assert_eq!(grant_time(&q, &others[1]), Some(2));
    q.jobs.retain(|job| !others[..2].contains(&job.key));
    q.step(Sample {
        pressure: Pressure::Warning,
        available_mib: 4400,
        ..sample(4.)
    });
    assert_eq!(grant_time(&q, &others[2]), None);
    q.step(sample(6.));
    assert_eq!(grant_time(&q, &big), Some(4));
}

#[test]
fn light_checks_still_wait_under_critical_pressure() {
    let mut q = Queue::default();
    enqueue(&mut q, "a", 3072);
    enqueue(&mut q, "b", 1024);
    for s in [
        Sample {
            pressure: Pressure::Critical,
            ..sample(2.)
        },
        Sample {
            disk_mib: 8000,
            ..sample(4.)
        },
    ] {
        q.step(s);
        assert!(q.jobs.iter().all(|job| matches!(job.phase, Phase::Queued)));
    }
}

#[test]
fn owner_keeps_one_request_past_both_old_timeouts_and_executes_once() {
    let mut q = Queue::default();
    let key = enqueue(&mut q, "a", 3072);
    let req = claim("a", 3072);
    for t in (0..=900).step_by(10) {
        let now = f64::from(t);
        q.beat(&req.owner, now);
        q.step(Sample {
            pressure: Pressure::Critical,
            cpu_busy: 1000 + 30 * u64::try_from(t).unwrap(),
            ..sample(now)
        });
        assert!(
            matches!(q.poll(req.clone(),now).unwrap(),Poll::Pending {key: ref id,..} if id==&key)
        );
    }
    q.step(Sample {
        cpu_busy: 1000 + 30 * 902,
        ..sample(902.)
    });
    assert!(matches!(q.poll(req.clone(),902.).unwrap(),Poll::Start {key: ref id,..} if id==&key));
    assert!(q.poll(req, 903.).is_err());
}

#[test]
fn expired_grant_is_revalidated_in_place_before_launch() {
    let mut q = Queue::default();
    let id = enqueue(&mut q, "a", 1024);
    q.step(sample(10.));
    assert!(matches!(q.poll(claim("a",1024),24.).unwrap(),Poll::Pending{key,..} if id==key));
    q.step(sample(25.));
    assert!(matches!(q.poll(claim("a",1024),25.).unwrap(),Poll::Start{key,..} if id==key));
}

#[test]
fn session_poll_retains_queue_position_and_executes_one_time() {
    let mut q = Queue::default();
    let first = enqueue(&mut q, "a", 1024);
    let second = enqueue(&mut q, "b", 1024);
    assert!(matches!(
        q.poll(claim("b", 1024), 1.).unwrap(),
        Poll::Pending { position: 2, .. }
    ));
    q.step(sample(2.));
    assert!(matches!(
        q.poll(claim("b", 1024), 2.).unwrap(),
        Poll::Pending { position: 1, .. }
    ));
    assert!(matches!(q.poll(claim("a",1024),3.).unwrap(),Poll::Start{key,..} if key==first));
    q.cancel_pending(&first, &claim("a", 1024).owner);
    q.cancel_pending(&second, &claim("a", 1024).owner);
    assert_eq!(q.jobs.len(), 2);
    q.cancel_pending(&second, &claim("b", 1024).owner);
    assert_eq!(q.jobs.len(), 1);
}

#[test]
fn poll_rechecks_pressure_and_matches_command_before_consuming_permit() {
    let mut q = Queue::default();
    let key = enqueue(&mut q, "a", 1024);
    q.step(sample(2.));
    let mut different = claim("a", 1024);
    different.digest = "f".repeat(64);
    assert!(matches!(q.poll(different,2.).unwrap(),Poll::Pending{key:other,..} if other!=key));
    q.step(Sample {
        pressure: Pressure::Critical,
        ..sample(3.)
    });
    assert!(matches!(
        q.poll(claim("a", 1024), 3.).unwrap(),
        Poll::Pending { .. }
    ));
    q.step(sample(5.));
    assert!(matches!(
        q.poll(claim("a", 1024), 5.).unwrap(),
        Poll::Start { .. }
    ));
    assert!(q.poll(claim("a", 1024), 5.).is_err());
}

#[test]
fn abandoned_permit_is_released() {
    let mut q = Queue::default();
    enqueue(&mut q, "a", 1024);
    q.step(sample(0.));
    q.expire(91., |_| true, |_| false);
    assert!(q.jobs.is_empty());
}

#[test]
fn fifo_and_director_binding_across_sessions() {
    let mut q = Queue::default();
    let a = enqueue(&mut q, "a", 3072);
    let b = enqueue(&mut q, "b", 3072);
    let c = enqueue(&mut q, "c", 3072);
    q.step(sample(0.));
    assert_eq!(grant_time(&q, &a), Some(4));
    let mut wrong = claim("a", 3072);
    wrong.owner.director += 1;
    assert!(matches!(
        q.poll(wrong, 1.).unwrap(),
        Poll::Pending { position: 3, .. }
    ));
    q.step(sample(2.));
    q.step(sample(7.));
    assert_eq!(grant_time(&q, &b), Some(4));
    assert_eq!(grant_time(&q, &c), None);
    q.cancel_pending(&a, &claim("a", 3072).owner);
    q.step(sample(9.));
    assert_eq!(grant_time(&q, &c), Some(4));
}

#[test]
fn memory_blocks_then_reduces_parallelism() {
    let mut q = Queue::default();
    let a = enqueue(&mut q, "a", 3072);
    let b = enqueue(&mut q, "b", 3072);
    q.step(Sample {
        pressure: Pressure::Critical,
        ..sample(0.)
    });
    assert_eq!(q.jobs[0].reason, Some(Reason::Memory));
    q.step(Sample {
        available_mib: 4000,
        ..sample(5.)
    });
    assert_eq!(q.jobs[0].reason, Some(Reason::Memory));
    for t in [10., 15.] {
        q.step(Sample {
            pressure: Pressure::Warning,
            ..sample(t)
        });
    }
    assert_eq!(grant_time(&q, &a), Some(2));
    assert_eq!(q.jobs[1].reason, Some(Reason::Slots));
    q.step(sample(20.));
    assert_eq!(grant_time(&q, &b), Some(4));
}

#[test]
fn saturation_does_not_revoke_running_job_and_recovers() {
    let mut q = Queue::default();
    let a = enqueue(&mut q, "a", 3072);
    let b = enqueue(&mut q, "b", 3072);
    q.step(sample(0.));
    q.poll(claim("a", 3072), 0.).unwrap();
    for t in [15., 30., 45., 60.] {
        q.beat(&claim("b", 3072).owner, t);
        q.step(Sample {
            pressure: Pressure::Warning,
            ..sample(t)
        });
    }
    assert!(q.history.cpu_hot);
    assert_eq!(grant_time(&q, &a), Some(4));
    q.step(Sample {
        cpu_busy: 6800,
        ..sample(70.)
    });
    assert_eq!(grant_time(&q, &b), None);
    q.step(Sample {
        cpu_busy: 6900,
        ..sample(80.)
    });
    assert_eq!(grant_time(&q, &b), Some(4));
}

#[test]
fn disk_sweep_keeps_active_group_and_broadcasts_once_per_episode() {
    let mut q = Queue::default();
    let a = enqueue(&mut q, "a", 1024);
    q.step(sample(0.));
    q.poll(claim("a", 1024), 0.).unwrap();
    q.started(&a, process::id(), 1234).unwrap();
    q.expire(5., |_| false, |pgid| pgid == 1234);
    q.step(Sample {
        disk_mib: 9000,
        ..sample(6.)
    });
    let first = q.alert.clone().unwrap();
    q.step(Sample {
        disk_mib: 15000,
        ..sample(7.)
    });
    assert_eq!(q.alert.as_ref(), Some(&first));
    q.step(sample(8.));
    q.step(Sample {
        disk_mib: 8000,
        ..sample(9.)
    });
    assert_ne!(q.alert.as_ref(), Some(&first));
    assert_eq!(grant_time(&q, &a), Some(4));
}

#[test]
fn dead_director_and_telemetry_failure_do_not_run_build() {
    let mut q = Queue::default();
    enqueue(&mut q, "a", 1024);
    q.step(sample(0.));
    q.sample = None;
    assert!(matches!(
        q.poll(claim("a", 1024), 1.).unwrap(),
        Poll::Pending { .. }
    ));
    q.expire(2., |_| false, |_| false);
    assert!(q.jobs.is_empty());
}

#[test]
fn stopped_director_does_not_block_other_sessions_or_lose_its_ticket() {
    let mut q = Queue::default();
    let first = enqueue(&mut q, "a", 3072);
    let second = enqueue(&mut q, "b", 3072);
    q.step(Sample {
        pressure: Pressure::Critical,
        ..sample(30.)
    });
    q.beat(&claim("b", 3072).owner, 60.);
    q.step(sample(61.));
    assert_eq!(grant_time(&q, &second), Some(4));
    assert_eq!(grant_time(&q, &first), None);
    q.beat(&claim("a", 3072).owner, 62.);
    q.step(sample(63.));
    assert_eq!(grant_time(&q, &first), Some(4));
}
