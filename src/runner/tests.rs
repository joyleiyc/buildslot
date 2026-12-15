use std::{fs, thread};

use super::*;

#[test]
fn scoped_checks_and_full_builds_reserve_different_working_sets() {
    for (mib, cases) in [
        (
            1024,
            &[
                "go test ./service",
                "/usr/local/bin/go test -run TestAPI ./service",
                "go build ./main.go",
                "go vet .",
                "bun test lib/one.test.ts",
                "vitest run src/a.spec.ts",
                "clang -c a.c -o a.o",
                "go test -run TestOne",
                "clang++ -fsyntax-only one.cxx",
            ][..],
        ),
        (
            3072,
            &[
                "go test ./...",
                "go test ./service/...",
                "go test -race ./pkg",
                "go build ./gateway",
                "go test ./api ./router",
                "pnpm build",
                "docker build .",
                "bun test",
                "./build.sh",
                "go test -run",
                "gcc -c one.c two.c",
                "bun test lib/one.test.ts --watch",
            ][..],
        ),
    ] {
        for text in cases {
            let command: Vec<_> = text.split_whitespace().map(OsString::from).collect();
            assert_eq!(estimate(&command), mib, "{text}");
        }
    }
}

// Signal handlers and inherited environment are process-wide. Run only this
// case in a fresh test process so parallel tests never see either change.
fn isolated(case: impl FnOnce(&Path) -> Result<()>, diagnostic: Option<&str>) -> Result<()> {
    const CHILD: &str = "BUILDSLOT_RUNNER_TEST_CASE";
    let current = thread::current();
    let name = current.name().context("missing test name")?;
    if env::var_os(CHILD).as_deref() == Some(OsStr::new(name)) {
        let scratch = tempfile::tempdir()?;
        return case(scratch.path());
    }
    let output = Command::new(env::current_exe()?)
        .args(["--exact", name, "--nocapture"])
        .env(CHILD, name)
        .env("GOMAXPROCS", "100")
        .env("RAYON_NUM_THREADS", "1")
        .env("CARGO_BUILD_JOBS", "0")
        .env("CMAKE_BUILD_PARALLEL_LEVEL", "bad")
        .env_remove("BUILDSLOT_THREADS")
        .env_remove("npm_config_jobs")
        .env_remove("MAKEFLAGS")
        .output()?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && stdout.contains(name),
        "{output:?}"
    );
    if let Some(message) = diagnostic {
        assert!(
            stderr.contains(message),
            "missing {message:?} in {stderr:?}"
        );
    }
    Ok(())
}

#[test]
fn execution_deadline_applies_to_the_running_command() -> Result<()> {
    isolated(
        |scratch| {
            let mut group = None;
            let code = execute(
                &["/bin/sleep".into(), "5".into()],
                scratch,
                Some(2),
                Some(Duration::from_millis(50)),
                |pid| {
                    group = Pid::from_raw(pid.try_into()?);
                    assert_ne!(group, Some(process::getpgrp()));
                    Ok(())
                },
                || Control::Continue,
            )?;
            assert_eq!(code, 124);
            assert_eq!(
                process::test_kill_process_group(group.context("no registered group")?),
                Err(Errno::SRCH)
            );
            Ok(())
        },
        Some("execution timed out"),
    )
}

#[test]
fn child_result_and_private_scratch_survive_until_foreground_exit() -> Result<()> {
    let script = r#"
        set -eu
        test "$TMPDIR" = "$1" && test "$GOTMPDIR" = "$1" && test "$BUILDSLOT_TMP" = "$1" || exit 1
        printf '%s' tmp > "$TMPDIR/output"
        printf '%s' "$GOMAXPROCS $BUILDSLOT_THREADS $RAYON_NUM_THREADS $CARGO_BUILD_JOBS $CMAKE_BUILD_PARALLEL_LEVEL $npm_config_jobs $MAKEFLAGS" > "$1/limits"
        exit 17
    "#;
    isolated(
        |scratch| {
            let command = [
                "/bin/sh".into(),
                "-c".into(),
                script.into(),
                "sh".into(),
                scratch.into(),
            ];
            let code = execute(
                &command,
                scratch,
                Some(2),
                None,
                |_| Ok(()),
                || Control::Continue,
            )?;
            assert_eq!(code, 17);
            assert_eq!(fs::read_to_string(scratch.join("output"))?, "tmp");
            assert_eq!(
                fs::read_to_string(scratch.join("limits"))?,
                "2 2 1 2 2 2 -j2"
            );
            assert_eq!(env::var("GOMAXPROCS")?, "100");
            Ok(())
        },
        None,
    )
}

#[test]
fn cancellation_still_reaches_a_throttled_build() -> Result<()> {
    isolated(
        |scratch| {
            let mut group = None;
            let mut controls = [Control::Throttle, Control::Cancel].into_iter();
            let code = execute(
                &["/bin/sleep".into(), "5".into()],
                scratch,
                Some(2),
                Some(Duration::from_secs(3)),
                |pid| {
                    group = Pid::from_raw(pid.try_into()?);
                    Ok(())
                },
                || {
                    controls
                        .next()
                        .expect("unexpected control check after cancel")
                },
            )?;
            assert_eq!(code, 130);
            assert_eq!(
                process::test_kill_process_group(group.context("no registered group")?),
                Err(Errno::SRCH)
            );
            Ok(())
        },
        None,
    )
}

#[test]
fn unrestricted_build_keeps_parent_limits_and_priority_but_remains_cancellable() -> Result<()> {
    use std::cell::Cell;

    let script = r#"
        set -eu
        test "$TMPDIR" = "$1" && test "$GOTMPDIR" = "$1" && test "$BUILDSLOT_TMP" = "$1" || exit 1
        test -z "${BUILDSLOT_THREADS+x}${MAKEFLAGS+x}${npm_config_jobs+x}" || exit 2
        printf '%s' "$GOMAXPROCS $RAYON_NUM_THREADS $CARGO_BUILD_JOBS $CMAKE_BUILD_PARALLEL_LEVEL" > "$1/limits"
        exec /bin/sleep 5
    "#;
    isolated(
        |scratch| {
            let command = [
                "/bin/sh".into(),
                "-c".into(),
                script.into(),
                "sh".into(),
                scratch.into(),
            ];
            let group = Cell::new(None);
            let parent_priority = process::getpriority_process(None)?;
            let mut requested_throttle = false;
            let code = execute(
                &command,
                scratch,
                None,
                Some(Duration::from_secs(3)),
                |pid| {
                    group.set(Pid::from_raw(pid.try_into()?));
                    Ok(())
                },
                || {
                    if requested_throttle {
                        assert_eq!(
                            process::getpriority_process(group.get()),
                            Ok(parent_priority)
                        );
                        Control::Cancel
                    } else {
                        requested_throttle = true;
                        Control::Throttle
                    }
                },
            )?;
            assert_eq!(code, 130);
            assert_eq!(fs::read_to_string(scratch.join("limits"))?, "100 1 0 bad");
            assert_eq!(
                process::test_kill_process_group(group.get().context("no registered group")?),
                Err(Errno::SRCH)
            );
            Ok(())
        },
        None,
    )
}

#[test]
fn registration_failure_or_supervisor_signal_reaps_the_owned_group() -> Result<()> {
    isolated(
        |scratch| {
            for cancel in [false, true] {
                let mut group = None;
                let result = execute(
                    &["/bin/sleep".into(), "5".into()],
                    scratch,
                    Some(1),
                    None,
                    |pid| {
                        group = Pid::from_raw(pid.try_into()?);
                        if !cancel {
                            anyhow::bail!("registration rejected");
                        }
                        signal_hook::low_level::raise(SIGTERM)?;
                        Ok(())
                    },
                    || Control::Continue,
                );
                if cancel {
                    assert_eq!(result?, 128 + SIGTERM);
                } else {
                    assert!(result.is_err_and(|e| e.to_string().contains("registration rejected")));
                }
                assert_eq!(
                    process::test_kill_process_group(group.context("no registered group")?),
                    Err(Errno::SRCH)
                );
            }
            let command = ["/bin/sh".into(), "-c".into(), "kill -TERM $$".into()];
            let code = execute(
                &command,
                scratch,
                Some(1),
                None,
                |_| Ok(()),
                || Control::Continue,
            )?;
            assert_eq!(code, 128 + SIGTERM);
            Ok(())
        },
        None,
    )
}
