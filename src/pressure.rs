//! Read-only host sampling and admission decisions shared by build queue controllers.

use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use rustix::time::{self, ClockId};
use serde::{Deserialize, Serialize};

pub(crate) const LIGHT_MIB: u64 = 1024;
const MIB: u64 = 1024 * 1024;
const STARTUP_SECONDS: f64 = 20.0;
const MAX_GAP_SECONDS: f64 = 30.0;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Policy {
    pub enabled: bool,
    pub max_jobs: usize,
    pub warning_max_jobs: usize,
    pub max_memory_percent: u64,
    pub reserve_mib: u64,
    pub warning_reserve_mib: u64,
    pub low_memory_mib: u64,
    pub light_mib: u64,
    pub default_mib: u64,
    pub warning_max_mib: u64,
    pub threads: u32,
    pub warning_threads: u32,
    pub max_passes: u8,
    pub cpu_percent: u32,
    pub cpu_hot_seconds: u32,
    pub cpu_recover_seconds: u32,
    pub disk_low_mib: u64,
    pub disk_resume_mib: u64,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            enabled: true,
            max_jobs: 2,
            warning_max_jobs: 2,
            max_memory_percent: 50,
            reserve_mib: 2048,
            warning_reserve_mib: 2560,
            low_memory_mib: 6144,
            light_mib: LIGHT_MIB,
            default_mib: 3072,
            warning_max_mib: 3072,
            threads: 4,
            warning_threads: 2,
            max_passes: 2,
            cpu_percent: 95,
            cpu_hot_seconds: 60,
            cpu_recover_seconds: 20,
            disk_low_mib: 12288,
            disk_resume_mib: 16384,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Pressure {
    Normal,
    Warning,
    Critical,
}

impl TryFrom<u32> for Pressure {
    type Error = anyhow::Error;

    fn try_from(level: u32) -> Result<Self> {
        // kern.memorystatus_vm_pressure_level exports DISPATCH_MEMORYPRESSURE_* flags.
        match level {
            1 => Ok(Self::Normal),
            2 => Ok(Self::Warning),
            4 => Ok(Self::Critical),
            _ => bail!("invalid Darwin memory pressure level {level}"),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Sample {
    pub(crate) total_mib: u64,
    pub(crate) available_mib: u64,
    pub(crate) pressure: Pressure,
    pub(crate) cpu_busy: u64,
    pub(crate) cpu_total: u64,
    pub(crate) cores: u32,
    pub(crate) disk_mib: u64,
    pub(crate) mono: f64,
}

/// Flat queue state. A missing baseline starts a fresh observation window.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct History {
    pub(crate) disk_low: bool,
    pub(crate) cpu_hot: bool,
    pub(crate) cpu_percent: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) mono: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cpu_busy: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cpu_total: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cpu_since: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    start_mono: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    start_mib: Option<u64>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Reason {
    Cpu,
    Memory,
    Disk,
    Slots,
}

/// Seconds on the same `CLOCK_MONOTONIC` timeline in every controller and worker.
pub(crate) fn uptime() -> f64 {
    let now = time::clock_gettime(ClockId::Monotonic);
    std::time::Duration::try_from(now)
        .unwrap_or_default()
        .as_secs_f64()
}

fn disk_mib(volume: &Path) -> Result<u64> {
    let disk = rustix::fs::statvfs(volume)
        .with_context(|| format!("reading free space on {}", volume.display()))?;
    let bytes = disk
        .f_bavail
        .checked_mul(disk.f_frsize)
        .context("invalid volume size")?;
    Ok(bytes / MIB)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub(crate) fn sample(_volume: &Path) -> Result<Sample> {
    bail!("host pressure sampling requires macOS or Linux")
}

#[cfg(any(target_os = "linux", test))]
mod linux;
#[cfg(target_os = "linux")]
pub(crate) use linux::sample;

#[cfg(target_os = "macos")]
pub(crate) use darwin::sample;

#[cfg(target_os = "macos")]
mod darwin {
    use std::ffi::CStr;
    use std::{io, ptr};

    use anyhow::{Context, ensure};

    use super::{MIB, Path, Pressure, Result, Sample, disk_mib, uptime};

    fn sysctl<const N: usize>(name: &CStr) -> Result<[u8; N]> {
        let mut bytes = [0; N];
        let mut len = N;
        // SAFETY: name is terminated, bytes covers len bytes, and the null newp requests a read.
        let status = unsafe {
            libc::sysctlbyname(
                name.as_ptr(),
                bytes.as_mut_ptr().cast(),
                &raw mut len,
                ptr::null_mut(),
                0,
            )
        };
        if status != 0 {
            return Err(io::Error::last_os_error()).with_context(|| format!("reading {name:?}"));
        }
        ensure!(len == N, "unexpected size {len} for {name:?}");
        Ok(bytes)
    }

    fn cpu_ticks() -> Result<(u64, u64)> {
        // mach/mach_init.h and mach/mach_port.h in the Darwin SDK.
        unsafe extern "C" {
            static mut mach_task_self_: libc::mach_port_t;
            fn mach_host_self() -> libc::mach_port_t;
            fn mach_port_deallocate(
                task: libc::mach_port_t,
                name: libc::mach_port_t,
            ) -> libc::kern_return_t;
        }

        let mut ticks = [0_u32; libc::CPU_STATE_MAX as usize];
        let mut count = u32::try_from(ticks.len())?;
        // SAFETY: HOST_CPU_LOAD_INFO writes count natural_t words into ticks. The task port
        // belongs to this process. Release the acquired host right once, even on failure.
        let status = unsafe {
            let host = mach_host_self();
            let status = libc::host_statistics(
                host,
                libc::HOST_CPU_LOAD_INFO,
                ticks.as_mut_ptr().cast(),
                &raw mut count,
            );
            mach_port_deallocate(mach_task_self_, host);
            status
        };
        ensure!(
            status == 0 && count as usize == ticks.len(),
            "unable to read host CPU counters (status {status}, count {count})"
        );
        let total: u64 = ticks.into_iter().map(u64::from).sum();
        ensure!(total != 0, "empty host CPU counters");
        let idle = u64::from(ticks[libc::CPU_STATE_IDLE as usize]);
        Ok((total - idle, total))
    }

    /// Returns an error if any resource cannot be measured reliably.
    pub(crate) fn sample(volume: &Path) -> Result<Sample> {
        let total_mib = u64::from_ne_bytes(sysctl(c"hw.memsize")?) / MIB;
        let cores = u32::from_ne_bytes(sysctl(c"hw.logicalcpu")?);
        let percent = u32::from_ne_bytes(sysctl(c"kern.memorystatus_level")?);
        let level = u32::from_ne_bytes(sysctl(c"kern.memorystatus_vm_pressure_level")?);
        let pressure = Pressure::try_from(level)?;
        ensure!(
            total_mib != 0 && cores != 0 && percent <= 100,
            "invalid Darwin resource readings"
        );
        let disk_mib = disk_mib(volume)?;
        let (cpu_busy, cpu_total) = cpu_ticks()?;
        Ok(Sample {
            total_mib,
            available_mib: total_mib * u64::from(percent) / 100,
            pressure,
            cpu_busy,
            cpu_total,
            cores,
            disk_mib,
            mono: uptime(),
        })
    }
}

fn cpu_blocked(policy: &Policy, sample: &Sample, history: &History, next: &mut History) -> bool {
    let now = sample.mono;
    if !now.is_finite() || now < 0.0 || sample.cpu_busy > sample.cpu_total || sample.cpu_total == 0
    {
        return true;
    }
    next.mono = Some(now);
    next.cpu_busy = Some(sample.cpu_busy);
    next.cpu_total = Some(sample.cpu_total);
    let (Some(mono), Some(busy), Some(total)) = (history.mono, history.cpu_busy, history.cpu_total)
    else {
        return next.cpu_hot;
    };
    let elapsed = now - mono;
    if elapsed >= 0.0 && sample.cpu_total == total && sample.cpu_busy == busy {
        // CPU counters may repeat. Keep the original baseline and streak.
        next.mono = Some(mono);
        next.cpu_since = history.cpu_since;
        return true;
    }
    // A reset or wrap blocks this poll but leaves the new baseline in place.
    if elapsed <= 0.0 || sample.cpu_total <= total || sample.cpu_busy < busy {
        return true;
    }
    let used = sample.cpu_busy - busy;
    let ticks = sample.cpu_total - total;
    if used > ticks {
        return true;
    }
    if elapsed > MAX_GAP_SECONDS {
        next.cpu_hot = false;
        return false;
    }
    let scaled = 100 * u128::from(used);
    // Only the display value is rounded. Admission uses exact counter deltas.
    let basis_points = u32::try_from(scaled * 100 / u128::from(ticks)).ok();
    next.cpu_percent = basis_points.map(|n| f64::from(n) / 100.0);
    let saturated = scaled >= u128::from(policy.cpu_percent) * u128::from(ticks);
    if saturated != history.cpu_hot {
        let since = history.cpu_since.unwrap_or(mono);
        let window = if saturated {
            policy.cpu_hot_seconds
        } else {
            policy.cpu_recover_seconds
        };
        if now - since >= f64::from(window) {
            next.cpu_hot = saturated;
        } else {
            next.cpu_since = Some(since);
        }
    }
    next.cpu_hot
}

impl History {
    fn startup(&self, now: f64, active_count: usize) -> Option<(f64, u64)> {
        let start = self.start_mono?;
        (active_count > 0 && (0.0..STARTUP_SECONDS).contains(&(now - start)))
            .then_some((start, self.start_mib?))
    }
}

impl Policy {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.max_jobs > 0 && self.warning_max_jobs > 0,
            "max_jobs and warning_max_jobs must be positive"
        );
        ensure!(
            self.threads > 0 && self.warning_threads > 0,
            "threads and warning_threads must be positive"
        );
        ensure!(
            (1..=100).contains(&self.max_memory_percent),
            "max_memory_percent must be between 1 and 100"
        );
        ensure!(
            (1..=100).contains(&self.cpu_percent),
            "cpu_percent must be between 1 and 100"
        );
        ensure!(
            self.cpu_hot_seconds > 0 && self.cpu_recover_seconds > 0,
            "cpu_hot_seconds and cpu_recover_seconds must be positive"
        );
        ensure!(
            self.disk_low_mib > 0 && self.disk_low_mib < self.disk_resume_mib,
            "expected 0 < disk_low_mib < disk_resume_mib"
        );
        ensure!(
            self.reserve_mib > 0 && self.reserve_mib <= self.warning_reserve_mib,
            "expected 0 < reserve_mib <= warning_reserve_mib"
        );
        ensure!(self.low_memory_mib > 0, "low_memory_mib must be positive");
        ensure!(
            self.light_mib > 0 && self.light_mib <= self.default_mib,
            "expected 0 < light_mib <= default_mib"
        );
        ensure!(
            u32::try_from(self.default_mib).is_ok(),
            "default_mib exceeds the job budget range"
        );
        ensure!(
            (1..=u64::from(u32::MAX)).contains(&self.warning_max_mib),
            "warning_max_mib is outside the job budget range"
        );
        Ok(())
    }

    fn slots(&self, sample: &Sample) -> usize {
        if sample.pressure == Pressure::Warning {
            self.max_jobs.min(self.warning_max_jobs)
        } else {
            self.max_jobs
        }
    }

    /// Whether every job in a concurrent group must fit the light budget.
    pub fn light_only(&self, sample: &Sample) -> bool {
        self.enabled
            && (sample.pressure == Pressure::Warning
                || sample.total_mib < 16384
                || sample.available_mib < self.low_memory_mib)
    }

    /// Leave one logical CPU free and share the remainder among eligible jobs.
    pub fn threads(&self, sample: &Sample) -> u32 {
        if !self.enabled {
            return self.threads;
        }
        let mut limit = self.threads;
        if sample.pressure == Pressure::Warning || sample.available_mib < self.low_memory_mib {
            limit = limit.min(self.warning_threads);
        }
        let slots = u32::try_from(self.slots(sample)).unwrap_or(u32::MAX);
        (sample.cores.saturating_sub(1) / slots).clamp(1, limit)
    }

    fn memory_reason(
        &self,
        sample: &Sample,
        active_mib: u64,
        active_count: usize,
        requested_mib: u64,
        start_mib: Option<u64>,
    ) -> Option<Reason> {
        let total = sample.total_mib;
        let free = sample.available_mib;
        if sample.pressure == Pressure::Critical || free > total || requested_mib == 0 {
            return Some(Reason::Memory);
        }
        // The queue also checks individual budgets, since an average can hide a heavy job.
        let light = requested_mib <= self.light_mib
            && u128::from(active_mib) <= active_count as u128 * u128::from(self.light_mib);
        if active_count >= self.slots(sample)
            || (active_count != 0 && !light && self.light_only(sample))
        {
            return Some(Reason::Slots);
        }
        let warning = sample.pressure == Pressure::Warning;
        let budget = u128::from(total) * u128::from(self.max_memory_percent) / 100;
        if (warning && requested_mib > self.warning_max_mib)
            || u128::from(active_mib) + u128::from(requested_mib) > budget
        {
            return Some(Reason::Memory);
        }
        let reserve = if warning && !light {
            self.warning_reserve_mib
        } else {
            self.reserve_mib
        };
        // Resident pages already reduce free. Cap it against the pre-launch reading only.
        let available = start_mib.map_or(free, |start| free.min(start.saturating_sub(active_mib)));
        (requested_mib > available.saturating_sub(reserve.max(total / 8))).then_some(Reason::Memory)
    }

    /// Recheck a grant against the latest observation, without advancing the CPU baseline.
    /// Both active totals exclude the ticket being consumed.
    pub fn permits_now(
        &self,
        sample: &Sample,
        history: &History,
        active_mib: u64,
        active_count: usize,
        requested_mib: u64,
    ) -> bool {
        if !self.enabled {
            return true;
        }
        if history.disk_low || history.cpu_hot || sample.disk_mib < self.disk_low_mib {
            return false;
        }
        let start_mib = history
            .startup(sample.mono, active_count)
            .map(|(_, mib)| mib);
        self.memory_reason(sample, active_mib, active_count, requested_mib, start_mib)
            .is_none()
    }

    /// Advance history even when admission is disabled or blocked by a higher priority reason.
    pub fn assess(
        &self,
        sample: &Sample,
        history: &History,
        active_mib: u64,
        active_count: usize,
        requested_mib: u64,
    ) -> (History, Option<Reason>) {
        let threshold = if history.disk_low {
            self.disk_resume_mib
        } else {
            self.disk_low_mib
        };
        let mut next = History {
            disk_low: sample.disk_mib < threshold,
            cpu_hot: history.cpu_hot,
            ..History::default()
        };
        let cpu = cpu_blocked(self, sample, history, &mut next);
        if let Some((start, mib)) = history.startup(sample.mono, active_count) {
            next.start_mono = Some(start);
            next.start_mib = Some(mib);
        }
        let reason = if !self.enabled {
            None
        } else if next.disk_low {
            Some(Reason::Disk)
        } else if cpu {
            Some(Reason::Cpu)
        } else {
            self.memory_reason(
                sample,
                active_mib,
                active_count,
                requested_mib,
                next.start_mib,
            )
        };
        if reason.is_none() && active_count == 0 {
            next.start_mono = Some(sample.mono);
            next.start_mib = Some(sample.available_mib);
        }
        (next, reason)
    }
}

#[cfg(test)]
mod tests;
