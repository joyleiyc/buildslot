use std::env;
use std::process::Command;

use anyhow::Context;

use super::*;

fn reading(seconds: u64) -> Sample {
    Sample {
        total_mib: 16384,
        available_mib: 8192,
        pressure: Pressure::Normal,
        cpu_busy: 1000 + 95 * seconds,
        cpu_total: 2000 + 100 * seconds,
        cores: 10,
        disk_mib: 20000,
        mono: std::time::Duration::from_secs(seconds).as_secs_f64(),
    }
}

#[test]
fn memory_limits() -> Result<()> {
    use Pressure::{Critical, Normal, Warning};
    use Reason::{Memory, Slots};

    for (available_mib, pressure, active, count, request, expected) in [
        (5120, Normal, 0, 0, 3072, None),
        (5119, Normal, 0, 0, 3072, Some(Memory)),
        (4096, Normal, 1024, 1, 1024, None),
        (6000, Normal, 3072, 1, 1024, Some(Slots)),
        (6144, Normal, 4096, 1, 4096, None),
        (12000, Normal, 4096, 1, 4097, Some(Memory)),
        (12000, Normal, 2048, 2, 1024, Some(Slots)),
        (5632, Warning, 0, 0, 3072, None),
        (5631, Warning, 0, 0, 3072, Some(Memory)),
        (9000, Warning, 0, 0, 3073, Some(Memory)),
        (3072, Warning, 0, 0, 1024, None),
        (3071, Warning, 0, 0, 1024, Some(Memory)),
        (4096, Warning, 1024, 1, 1024, None),
        (9000, Warning, 3072, 1, 1024, Some(Slots)),
        (9000, Warning, 1024, 1, 3072, Some(Slots)),
        (9000, Critical, 0, 0, 1024, Some(Memory)),
        (9000, Normal, 1, 1, u64::MAX, Some(Memory)),
    ] {
        let sample = Sample {
            available_mib,
            pressure,
            ..reading(0)
        };
        let (_, reason) =
            Policy::default().assess(&sample, &History::default(), active, count, request);
        assert_eq!(reason, expected, "{sample:?}, {active}/{count} + {request}");
    }
    // Unknown levels cannot enter the typed policy through either input path.
    let mut invalid = serde_json::to_value(reading(0))?;
    invalid["pressure"] = "unknown".into();
    assert!(serde_json::from_value::<Sample>(invalid).is_err());
    assert!(Pressure::try_from(3_u32).is_err());
    Ok(())
}

#[test]
fn startup_reservation_protects_against_lagging_measurement() {
    let (mut history, reason) =
        Policy::default().assess(&reading(0), &History::default(), 0, 0, 4096);
    assert_eq!(reason, None);
    for seconds in [1, 15, 20] {
        let (next, reason) = Policy::default().assess(&reading(seconds), &history, 4096, 1, 4096);
        assert_eq!(reason, (seconds < 20).then_some(Reason::Memory));
        history = next;
    }
}

#[test]
fn startup_does_not_charge_resident_pages_twice() {
    let mut sample = reading(0);
    sample.available_mib = 10240;
    let (first, _) = Policy::default().assess(&sample, &History::default(), 0, 0, 4096);
    let mut resident = reading(5);
    resident.available_mib = 6144;
    assert_eq!(
        Policy::default().assess(&resident, &first, 4096, 1, 4096).1,
        None
    );
}

#[test]
fn disk_hysteresis_and_priority_during_critical_memory() {
    let mut history = History::default();
    for (t, disk_mib, low) in [
        (0, 12288, false),
        (1, 12287, true),
        (2, 16383, true),
        (3, 16384, false),
    ] {
        let sample = Sample {
            pressure: Pressure::Critical,
            disk_mib,
            ..reading(t)
        };
        let (next, reason) = Policy::default().assess(&sample, &history, 0, 0, 3072);
        assert_eq!(next.disk_low, low);
        assert_eq!(
            reason,
            Some(if low { Reason::Disk } else { Reason::Memory })
        );
        history = next;
    }
}

#[test]
fn sustained_cpu_and_recovery() -> Result<()> {
    let mut state = serde_json::from_str("{}")?;
    for t in [0_u64, 15, 30, 45, 59, 60, 70, 80] {
        let mut sample = reading(t);
        sample.cpu_busy = 1000 + 95 * t.min(60) + 94 * t.saturating_sub(60);
        let (next, reason) = Policy::default().assess(&sample, &state, 0, 0, 3072);
        let percent = (t != 0).then_some(if t <= 60 { 95.0 } else { 94.0 });
        let hot = (60..80).contains(&t);
        assert_eq!(next.cpu_percent, percent, "at {t}s");
        assert_eq!(next.cpu_hot, hot, "at {t}s");
        assert_eq!(reason, hot.then_some(Reason::Cpu), "at {t}s");
        state = serde_json::from_slice(&serde_json::to_vec(&next)?)?;
    }
    Ok(())
}

#[test]
fn spikes_separated_by_dip_or_sampling_gap() {
    let mut history = History::default();
    for t in [0, 20, 40, 50, 70, 90, 150, 170] {
        let mut sample = reading(t);
        sample.cpu_busy = 1000 + 100 * t - if t >= 50 { 200 } else { 0 };
        let (next, reason) = Policy::default().assess(&sample, &history, 0, 0, 3072);
        assert_eq!(reason, None, "at {t}s");
        if t == 150 {
            assert_eq!(next.cpu_percent, None);
        }
        history = next;
    }
}

#[test]
fn invalid_deltas_block_and_rebaseline() -> Result<()> {
    let (first, _) = Policy::default().assess(&reading(10), &History::default(), 0, 0, 3072);
    let recovered = Sample {
        cpu_busy: 2250,
        ..reading(15)
    };
    for bad in [
        reading(9),
        reading(10),
        Sample {
            cpu_busy: 1900,
            ..reading(11)
        },
        Sample {
            cpu_busy: 2100,
            ..reading(11)
        },
        Sample {
            cpu_busy: 3101,
            ..reading(11)
        },
        Sample {
            mono: f64::NAN,
            ..reading(11)
        },
    ] {
        let (next, reason) = Policy::default().assess(&bad, &first, 0, 0, 3072);
        assert_eq!(reason, Some(Reason::Cpu), "{bad:?}");
        assert_eq!(next.cpu_percent, None);
        assert_eq!(
            Policy::default().assess(&recovered, &next, 0, 0, 3072).1,
            None,
            "{bad:?}"
        );
    }
    let mut negative = serde_json::to_value(reading(11))?;
    negative["cpu_busy"] = (-1).into();
    assert!(serde_json::from_value::<Sample>(negative).is_err());
    Ok(())
}

#[test]
fn repeated_snapshot_preserves_shared_cpu_window() -> Result<()> {
    let history = serde_json::from_str(
        r#"{"mono":30,"cpu_busy":3850,"cpu_total":5000,"cpu_since":0,"cpu_hot":false,"disk_low":false}"#,
    )?;
    let repeated = Sample {
        mono: 31.0,
        ..reading(30)
    };
    let (next, reason) = Policy::default().assess(&repeated, &history, 0, 0, 3072);
    assert_eq!(reason, Some(Reason::Cpu));
    assert_eq!(next.mono, Some(30.0));
    let (next, reason) = Policy::default().assess(&reading(60), &next, 0, 0, 3072);
    assert_eq!(reason, Some(Reason::Cpu));
    assert!(next.cpu_hot);
    Ok(())
}

#[test]
fn threads_leave_capacity_for_other_jobs() {
    let mut sample = reading(0);
    for (cores, expected) in [(1, 1), (2, 1), (5, 2), (8, 3), (10, 4)] {
        sample.cores = cores;
        assert_eq!(Policy::default().threads(&sample), expected);
    }
    sample.available_mib = 6143;
    assert_eq!(Policy::default().threads(&sample), 2);
    sample.available_mib = 6144;
    assert_eq!(Policy::default().threads(&sample), 4);
    sample.pressure = Pressure::Warning;
    assert_eq!(Policy::default().threads(&sample), 2);
}

#[test]
fn partial_config_clamps_warning_limits_and_rejects_invalid_values() -> Result<()> {
    let one: Policy = serde_json::from_str(r#"{"max_jobs":1}"#)?;
    one.validate()?;
    let mut sample = reading(0);
    sample.pressure = Pressure::Warning;
    let (_, blocked) = one.assess(&sample, &History::default(), 512, 1, 512);
    assert_eq!(blocked, Some(Reason::Slots));
    assert!(serde_json::from_str::<Policy>(r#"{"max_job":2}"#).is_err());
    for invalid in [
        r#"{"max_jobs":0}"#,
        r#"{"warning_max_jobs":0}"#,
        r#"{"max_memory_percent":101}"#,
        r#"{"cpu_percent":0}"#,
        r#"{"threads":0}"#,
        r#"{"cpu_hot_seconds":0}"#,
        r#"{"light_mib":4096}"#,
        r#"{"disk_resume_mib":10000}"#,
        r#"{"default_mib":4294967296}"#,
    ] {
        assert!(
            serde_json::from_str::<Policy>(invalid)?.validate().is_err(),
            "{invalid}"
        );
    }
    Ok(())
}

#[test]
fn disabled_admission_tracks_pressure_without_blocking() {
    let policy = Policy {
        enabled: false,
        ..Policy::default()
    };
    let sample = Sample {
        pressure: Pressure::Critical,
        disk_mib: 0,
        available_mib: 0,
        ..reading(30)
    };
    let history = History {
        cpu_hot: true,
        ..History::default()
    };
    let (next, reason) = policy.assess(&sample, &history, 32768, 12, 8192);
    assert_eq!(reason, None);
    assert!(next.disk_low && next.cpu_hot);
    assert_eq!(next.mono, Some(30.0));
    assert!(!policy.light_only(&sample));
    assert!(policy.permits_now(&sample, &next, 32768, 12, 8192));
}

#[test]
fn configurable_slots_allow_more_than_two_light_jobs() {
    let policy = Policy {
        max_jobs: 4,
        warning_max_jobs: 3,
        ..Policy::default()
    };
    let history = History::default();
    let mut sample = reading(0);
    assert_eq!(policy.assess(&sample, &history, 3072, 3, 1024).1, None);
    assert_eq!(
        policy.assess(&sample, &history, 4096, 4, 1024).1,
        Some(Reason::Slots)
    );
    sample.pressure = Pressure::Warning;
    assert_eq!(policy.assess(&sample, &history, 2048, 2, 1024).1, None);
    assert_eq!(
        policy.assess(&sample, &history, 3072, 3, 1024).1,
        Some(Reason::Slots)
    );
    assert_eq!(
        policy.assess(&sample, &history, 2049, 2, 1024).1,
        Some(Reason::Slots)
    );
}

#[test]
fn consumption_rechecks_pressure_without_charging_the_ticket_twice() {
    let policy = Policy::default();
    let mut sample = Sample {
        available_mib: 5120,
        ..reading(0)
    };
    let (history, reason) = policy.assess(&sample, &History::default(), 0, 0, 3072);
    assert_eq!(reason, None);
    assert!(policy.permits_now(&sample, &history, 0, 0, 3072));
    sample.available_mib -= 1;
    assert!(!policy.permits_now(&sample, &history, 0, 0, 3072));
    sample = reading(10);
    assert!(!policy.permits_now(&sample, &history, 3072, 1, 1024));
    sample = reading(20);
    assert!(policy.permits_now(&sample, &history, 3072, 1, 1024));
    let hot = History {
        cpu_hot: true,
        ..History::default()
    };
    let low = History {
        disk_low: true,
        ..History::default()
    };
    assert!(!policy.permits_now(&sample, &hot, 0, 0, 3072));
    assert!(!policy.permits_now(&sample, &low, 0, 0, 3072));
}

#[test]
fn tuned_memory_thresholds_apply_to_both_admission_and_consumption() {
    let policy = Policy {
        max_memory_percent: 25,
        reserve_mib: 3072,
        warning_reserve_mib: 4096,
        low_memory_mib: 7168,
        light_mib: 512,
        warning_max_mib: 2048,
        threads: 3,
        warning_threads: 1,
        ..Policy::default()
    };
    for (available_mib, pressure, active, request, reason) in [
        (8192, Pressure::Normal, 0, 4096, None),
        (8192, Pressure::Normal, 0, 4097, Some(Reason::Memory)),
        (7167, Pressure::Normal, 0, 4096, Some(Reason::Memory)),
        (7167, Pressure::Normal, 512, 513, Some(Reason::Slots)),
        (7167, Pressure::Normal, 512, 512, None),
        (6144, Pressure::Warning, 0, 2048, None),
        (6143, Pressure::Warning, 0, 2048, Some(Reason::Memory)),
        (8192, Pressure::Warning, 0, 2049, Some(Reason::Memory)),
    ] {
        let sample = Sample {
            available_mib,
            pressure,
            ..reading(0)
        };
        let count = usize::from(active != 0);
        let history = History::default();
        assert_eq!(
            policy.assess(&sample, &history, active, count, request).1,
            reason
        );
        assert_eq!(
            policy.permits_now(&sample, &history, active, count, request),
            reason.is_none()
        );
        assert_eq!(
            policy.threads(&sample),
            if pressure == Pressure::Warning || available_mib < 7168 {
                1
            } else {
                3
            }
        );
    }
}

#[test]
fn custom_cpu_and_disk_thresholds_advance_while_blocked() {
    let policy = Policy {
        cpu_percent: 80,
        cpu_hot_seconds: 5,
        cpu_recover_seconds: 2,
        disk_low_mib: 5000,
        disk_resume_mib: 6000,
        ..Policy::default()
    };
    let mut history = History::default();
    for (t, disk_mib, expected) in [
        (0, 4999, Some(Reason::Disk)),
        (5, 5999, Some(Reason::Disk)),
        (6, 6000, Some(Reason::Cpu)),
        (7, 5500, None),
    ] {
        let sample = Sample {
            cpu_busy: 1000 + 80 * t.min(5),
            disk_mib,
            ..reading(t)
        };
        let (next, reason) = policy.assess(&sample, &history, 0, 0, 3072);
        assert_eq!(reason, expected, "at {t}s");
        history = next;
    }
}

#[test]
fn grants_use_one_clock_across_director_and_worker_processes() -> Result<()> {
    const PROBE: &str = "BUILDSLOT_TEST_CLOCK_PROBE";
    if env::var_os(PROBE).is_some() {
        println!("\nclock={}", uptime());
        return Ok(());
    }
    let start = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
    let start = std::time::Duration::try_from(start)?.as_secs_f64();
    let output = Command::new(env::current_exe()?)
        .args([
            "grants_use_one_clock_across_director_and_worker_processes",
            "--nocapture",
        ])
        .env(PROBE, "1")
        .output()?;
    assert!(output.status.success(), "{output:?}");
    let stdout = std::str::from_utf8(&output.stdout)?;
    let other: f64 = stdout
        .lines()
        .find_map(|line| line.strip_prefix("clock="))
        .context("missing child clock reading")?
        .parse()?;
    assert!(start <= other && other <= uptime(), "{start} vs {other}");
    Ok(())
}
