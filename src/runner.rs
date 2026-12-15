//! Run an admitted foreground build in its own session, with inherited stdio.

use std::env;
use std::ffi::{OsStr, OsString};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use rustix::io::Errno;
use rustix::process::{self, Pid, Signal, WaitId, WaitIdOptions, WaitIdStatus};
use signal_hook::consts::{SIGCHLD, SIGHUP, SIGINT, SIGTERM};
use signal_hook::iterator::{backend::SignalDelivery, exfiltrator::SignalOnly};

use crate::pressure::LIGHT_MIB;

#[cfg(test)]
mod tests;

const DEFAULT_MIB: u64 = 3072;
const CONTROL_INTERVAL: Duration = Duration::from_millis(500);
const TERM_GRACE: Duration = Duration::from_secs(3);

/// An instruction from the caller for this build's private group.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Control {
    Continue,
    Throttle,
    Cancel,
}

/// Best-effort peak RSS for children reaped by this supervisor, rounded up.
/// Reports a process-wide high-water mark across all reaped children.
pub(crate) fn peak_mib() -> Option<u64> {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::uninit();
    // SAFETY: getrusage writes one rusage into the aligned buffer. On success
    // it has initialized the ru_maxrss field read below.
    let peak = unsafe {
        if libc::getrusage(libc::RUSAGE_CHILDREN, usage.as_mut_ptr()) != 0 {
            return None;
        }
        usage.assume_init().ru_maxrss
    };
    let peak = u64::try_from(peak).ok().filter(|&value| value != 0)?;
    // Darwin reports bytes, Linux and the other BSDs report KiB.
    let units_per_mib = if cfg!(target_vendor = "apple") {
        1 << 20
    } else {
        1 << 10
    };
    Some(peak.div_ceil(units_per_mib))
}

/// Discount only known, narrowly scoped command lines.
pub(crate) fn estimate(command: &[OsString]) -> u64 {
    let [program, args @ ..] = command else {
        return DEFAULT_MIB;
    };
    let scoped = match Path::new(program)
        .file_name()
        .and_then(|name| name.to_str())
    {
        Some("go") => scoped_go(args),
        Some("cc" | "gcc" | "clang" | "clang++") => {
            args.iter().any(|arg| arg == "-c" || arg == "-fsyntax-only")
                && args
                    .iter()
                    .filter(|arg| has_suffix(arg, &[b".c", b".cc", b".cpp", b".cxx"]))
                    .take(2)
                    .count()
                    == 1
        }
        Some("bun" | "vitest") => matches!(args, [action, file]
        if (action == "test" || action == "run") && has_suffix(file, &[
            b".test.js", b".test.ts", b".spec.js", b".spec.ts", b".test.tsx", b".spec.tsx",
        ])),
        _ => false,
    };
    if scoped { LIGHT_MIB } else { DEFAULT_MIB }
}

fn has_suffix(arg: &OsStr, suffixes: &[&[u8]]) -> bool {
    suffixes
        .iter()
        .any(|suffix| arg.as_bytes().ends_with(suffix))
}

fn scoped_go(args: &[OsString]) -> bool {
    let [action, targets @ ..] = args else {
        return false;
    };
    if !matches!(action.to_str(), Some("test" | "vet" | "build")) {
        return false;
    }
    let targets = match targets {
        [flag, _, rest @ ..] if action == "test" && flag == "-run" => rest,
        _ => targets,
    };
    match targets {
        [] => action != "build",
        [target] => {
            let path = target.as_bytes();
            (path.ends_with(b".go") && !path.starts_with(b"-"))
                || (action != "build"
                    && (path == b"." || path.starts_with(b"./"))
                    && !path.windows(3).any(|window| window == b"..."))
        }
        _ => false,
    }
}

fn environment(command: &mut Command, scratch: &Path, threads: Option<u32>) {
    command
        .env("TMPDIR", scratch)
        .env("GOTMPDIR", scratch)
        .env("BUILDSLOT_TMP", scratch);
    let Some(threads) = threads else {
        return;
    };
    let budget = threads.to_string();
    command.env("BUILDSLOT_THREADS", &budget);
    for key in [
        "GOMAXPROCS",
        "CMAKE_BUILD_PARALLEL_LEVEL",
        "CARGO_BUILD_JOBS",
        "RAYON_NUM_THREADS",
        "npm_config_jobs",
    ] {
        let within_budget = env::var(key).is_ok_and(|value| {
            value.bytes().all(|b| b.is_ascii_digit())
                && value
                    .parse::<u32>()
                    .is_ok_and(|n| (1..=threads).contains(&n))
        });
        if !within_budget {
            command.env(key, &budget);
        }
    }
    if env::var_os("MAKEFLAGS").is_none() {
        command.env("MAKEFLAGS", format!("-j{budget}"));
    }
}

// Wake immediately for cancellation or child exit without a polling thread.
type Events = SignalDelivery<UnixStream, SignalOnly>;

fn wait_for_event(events: &mut Events, duration: Duration) -> io::Result<()> {
    if duration.is_zero() {
        return Ok(());
    }
    let socket = events.get_read_mut();
    socket.set_read_timeout(Some(duration))?;
    match socket.read_exact(&mut [0]) {
        Ok(()) => Ok(()),
        Err(error) => match error.kind() {
            io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => {
                Ok(())
            }
            _ => Err(error),
        },
    }
}

struct Build {
    child: Child,
    reaped: bool,
}

impl Build {
    // setsid runs before exec. This is always the private session leader, never
    // a group obtained from a state file or inherited from the supervisor.
    fn group(&self) -> Pid {
        Pid::from_child(&self.child)
    }

    // Keep the leader waitable until the final group signal. Reaping it first
    // could let the OS reuse the number for an unrelated group.
    fn status(&self) -> rustix::io::Result<Option<WaitIdStatus>> {
        let flags = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
        rustix::io::retry_on_intr(|| process::waitid(WaitId::Pid(self.group()), flags))
    }

    fn signal(&self, signal: Signal) -> Result<()> {
        match process::kill_process_group(self.group(), signal) {
            Ok(()) | Err(Errno::SRCH) => Ok(()),
            // Darwin returns EPERM when the last member is already a zombie.
            // Only accept it after waitid confirms that our own leader exited.
            Err(Errno::PERM) if self.status()?.is_some() => Ok(()),
            Err(error) => Err(error).context("could not signal the build process group"),
        }
    }

    fn terminate(&self, events: &mut Events) -> Result<()> {
        if self.status()?.is_none() {
            self.signal(Signal::TERM)?;
            let sent = Instant::now();
            while sent.elapsed() < TERM_GRACE && self.status()?.is_none() {
                wait_for_event(events, TERM_GRACE.saturating_sub(sent.elapsed()))?;
            }
        }
        // Descendants can ignore TERM even if their leader has already gone.
        self.signal(Signal::KILL)
    }

    // A returned code overrides the child's status on timeout or cancellation.
    fn supervise(
        &self,
        events: &mut Events,
        launched: Instant,
        timeout: Option<Duration>,
        mut may_throttle: bool,
        mut control: impl FnMut() -> Control,
    ) -> Result<Option<i32>> {
        let mut checked = launched;
        loop {
            if let Some(signal) = events.pending().find(|&signal| signal != SIGCHLD) {
                return Ok(Some(128 + signal));
            }
            if let Some(status) = self.status()? {
                if status.killed() || status.dumped() {
                    self.signal(Signal::KILL)?;
                }
                return Ok(None);
            }
            if let Some(limit) = timeout
                && launched.elapsed() >= limit
            {
                let _ = writeln!(
                    io::stderr(),
                    "execution timed out after {} seconds (queue time excluded)",
                    limit.as_secs_f64()
                );
                return Ok(Some(124));
            }
            if checked.elapsed() >= CONTROL_INTERVAL {
                match control() {
                    Control::Cancel => return Ok(Some(130)),
                    Control::Throttle if may_throttle => {
                        // A build can finish or change credentials during sampling.
                        let _ = process::setpriority_pgrp(Some(self.group()), 15);
                        may_throttle = false;
                    }
                    Control::Throttle | Control::Continue => {}
                }
                checked = Instant::now();
            }
            let interval = CONTROL_INTERVAL.saturating_sub(checked.elapsed());
            let wait = timeout.map_or(interval, |limit| {
                interval.min(limit.saturating_sub(launched.elapsed()))
            });
            wait_for_event(events, wait)?;
        }
    }
}

impl Drop for Build {
    fn drop(&mut self) {
        // Last resort for an unwinding callback or failed supervision syscall.
        if !self.reaped && !matches!(self.status(), Err(Errno::CHILD)) {
            let _ = self.signal(Signal::KILL);
            let _ = self.child.try_wait();
        }
    }
}

/// Run after the caller has committed its supervisor PID and resource budget.
/// The caller owns the scratch directory and registers the private group once.
/// With no thread budget, the command inherits the caller's priority and limits.
///
/// # Errors
/// Returns setup, registration or supervision errors after stopping the build.
pub(crate) fn execute(
    command: &[OsString],
    scratch: &Path,
    threads: Option<u32>,
    timeout: Option<Duration>,
    started: impl FnOnce(u32) -> Result<()>,
    control: impl FnMut() -> Control,
) -> Result<i32> {
    let (read, write) = UnixStream::pair()?;
    let mut events =
        Events::with_pipe(read, write, SignalOnly, [SIGCHLD, SIGTERM, SIGHUP, SIGINT])?;
    let (program, args) = command.split_first().context("missing build command")?;
    let mut launch = if threads.is_some() {
        let mut nice = Command::new("/usr/bin/nice");
        nice.args(["-n", "8"]).arg(program);
        nice
    } else {
        Command::new(program)
    };
    launch.args(args);
    environment(&mut launch, scratch, threads);
    // SAFETY: setsid is async-signal-safe. The closure captures nothing and
    // uses only the syscall and allocation-free errno conversion after fork.
    unsafe {
        launch.pre_exec(|| process::setsid().map(|_| ()).map_err(io::Error::from));
    }
    if let Some(signal) = events.pending().find(|&signal| signal != SIGCHLD) {
        return Ok(128 + signal);
    }
    let mut build = Build {
        child: launch.spawn().context("could not start build")?,
        reaped: false,
    };
    let launched = Instant::now();
    drop(launch);
    let result = started(build.child.id())
        .and_then(|()| build.supervise(&mut events, launched, timeout, threads.is_some(), control));
    if !matches!(result, Ok(None)) {
        build.terminate(&mut events)?;
    }
    let status = build
        .child
        .wait()
        .context("could not wait for build exit")?;
    build.reaped = true;
    if let Some(code) = result? {
        return Ok(code);
    }
    status
        .code()
        .or_else(|| status.signal().map(|signal| 128 + signal))
        .context("build has no exit status")
}
