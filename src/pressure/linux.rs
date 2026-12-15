//! Linux host counters and memory limits visible to the sampling process.

use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path};

use anyhow::{Context, Result, bail, ensure};

use super::{MIB, Pressure};

#[cfg(target_os = "linux")]
pub(crate) fn sample(volume: &Path) -> Result<super::Sample> {
    use std::io::{BufRead, BufReader};

    let meminfo = fs::read_to_string("/proc/meminfo").context("reading /proc/meminfo")?;
    let mut memory = Memory::from_meminfo(&meminfo)?;
    if let Some(groups) = read_optional(Path::new("/proc/self/cgroup"))? {
        memory.apply_limits(Path::new("/sys/fs/cgroup"), &groups)?;
    }
    // CPU load is host-wide. The thread budget also respects affinity and CPU quotas.
    let cores = std::thread::available_parallelism().context("reading available CPUs")?;
    let disk_mib = super::disk_mib(volume)?;
    let stat = fs::File::open("/proc/stat").context("opening /proc/stat")?;
    let mut line = String::new();
    BufReader::new(stat)
        .read_line(&mut line)
        .context("reading /proc/stat")?;
    let (cpu_busy, cpu_total) = cpu_ticks(&line)?;
    Ok(super::Sample {
        total_mib: memory.total / MIB,
        available_mib: memory.available / MIB,
        pressure: memory.pressure(),
        cpu_busy,
        cpu_total,
        cores: u32::try_from(cores.get())?,
        disk_mib,
        mono: super::uptime(),
    })
}

fn cpu_ticks(line: &str) -> Result<(u64, u64)> {
    let mut fields = line.split_ascii_whitespace();
    ensure!(
        fields.next() == Some("cpu"),
        "missing aggregate CPU counters"
    );
    // Stop at steal. Linux already includes guest and guest_nice in user and nice.
    let mut ticks = [0_u64; 8];
    for value in &mut ticks {
        *value = fields
            .next()
            .context("incomplete CPU counters")?
            .parse()
            .context("invalid CPU counter")?;
    }
    let total = ticks
        .into_iter()
        .try_fold(0_u64, u64::checked_add)
        .context("CPU counter overflow")?;
    ensure!(total != 0, "empty CPU counters");
    let idle = ticks[3] + ticks[4]; // idle and iowait
    Ok((total - idle, total))
}

fn read_optional(path: &Path) -> Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

fn counter(text: &str, key: &str, unit: Option<&str>) -> Result<u64> {
    for line in text.lines() {
        let mut fields = line.split_ascii_whitespace();
        if fields.next() == Some(key) {
            let value = fields
                .next()
                .with_context(|| format!("missing {key} value"))?;
            ensure!(
                fields.next() == unit && fields.next().is_none(),
                "invalid {key} units"
            );
            return value
                .parse()
                .with_context(|| format!("invalid {key} value"));
        }
    }
    bail!("missing {key} counter")
}

/// Keep bytes until the final conversion so rounding cannot change the pressure level.
#[derive(Debug)]
struct Memory {
    total: u64,
    available: u64,
}

impl Memory {
    fn from_meminfo(text: &str) -> Result<Self> {
        let bytes = |key| {
            counter(text, key, Some("kB"))?
                .checked_mul(1024)
                .context("memory counter overflow")
        };
        let total = bytes("MemTotal:")?;
        let available = bytes("MemAvailable:")?;
        ensure!(
            total >= MIB && available <= total,
            "invalid /proc/meminfo readings"
        );
        Ok(Self { total, available })
    }

    fn pressure(&self) -> Pressure {
        // Linux has no Darwin pressure flags. Use 10% and 20% of usable RAM.
        if self.available <= self.total / 10 {
            Pressure::Critical
        } else if self.available <= self.total / 5 {
            Pressure::Warning
        } else {
            Pressure::Normal
        }
    }

    fn apply_limits(&mut self, root: &Path, groups: &str) -> Result<()> {
        let Some(path) = groups.lines().find_map(|line| line.strip_prefix("0::/")) else {
            return Ok(());
        };
        // A cgroup namespace can expose a path containing '..'. Stay within the mount.
        let relative = Path::new(path);
        let mut dir = root.to_path_buf();
        if relative
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
        {
            dir.push(relative);
        }
        loop {
            if let Some(limit) = read_optional(&dir.join("memory.max"))?
                && limit.trim() != "max"
            {
                self.cap(&dir, limit.trim())
                    .with_context(|| format!("reading memory limits in {}", dir.display()))?;
            }
            if dir == root {
                break;
            }
            dir.pop();
        }
        Ok(())
    }

    fn cap(&mut self, dir: &Path, limit: &str) -> Result<()> {
        let limit: u64 = limit.parse().context("invalid memory.max")?;
        let current: u64 = fs::read_to_string(dir.join("memory.current"))?
            .trim()
            .parse()
            .context("invalid memory.current")?;
        let stat = fs::read_to_string(dir.join("memory.stat"))?;
        let inactive = counter(&stat, "inactive_file", None)?;
        // Inactive file cache is reclaimable. Host and ancestor readings overlap,
        // so each constrains headroom independently, without adding reservations.
        let used = current.saturating_sub(inactive);
        self.total = self.total.min(limit);
        self.available = self.available.min(limit.saturating_sub(used));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guest_time_is_counted_once_and_io_wait_is_idle() -> Result<()> {
        let ticks = cpu_ticks("cpu  100 20 30 400 40 5 6 7 80 10\n")?;
        assert_eq!(ticks, (168, 608));
        Ok(())
    }

    #[test]
    fn invalid_cpu_counters_cannot_produce_a_baseline() {
        for line in [
            "cpu0 1 2 3 4 5 6 7 8",
            "cpu 1 2 3 4 5 6 7",
            "cpu 1 2 -3 4 5 6 7 8",
            "cpu 0 0 0 0 0 0 0 0",
            "cpu 1 0 0 18446744073709551615 0 0 0 0",
        ] {
            assert!(cpu_ticks(line).is_err(), "{line}");
        }
    }

    #[test]
    fn available_includes_reclaimable_memory_and_thresholds_use_unrounded_bytes() -> Result<()> {
        for (kib, expected) in [
            (1024, Pressure::Critical),
            (1025, Pressure::Warning),
            (2048, Pressure::Warning),
            (2049, Pressure::Normal),
        ] {
            let text = format!(
                "MemTotal: 10240 kB\nMemFree: 10 kB\nMemAvailable: {kib} kB\nCached: 100 kB"
            );
            let memory = Memory::from_meminfo(&text)?;
            assert_eq!(memory.available, kib * 1024);
            assert_eq!(memory.pressure(), expected);
        }
        Ok(())
    }

    #[test]
    fn invalid_memory_readings_fail_closed() {
        for text in [
            "MemTotal: 1024 kB\nMemFree: 100 kB",
            "MemTotal: 1024 kB\nMemAvailable: 1025 kB",
            "MemTotal: 1024 kB\nMemAvailable: 512 MB",
            "MemTotal: 0 kB\nMemAvailable: 0 kB",
            "MemTotal: 18446744073709551615 kB\nMemAvailable: 10 kB",
        ] {
            assert!(Memory::from_meminfo(text).is_err(), "{text}");
        }
    }

    #[test]
    fn nested_limits_cap_total_and_available_independently() -> Result<()> {
        let mount = tempfile::tempdir()?;
        let root = mount.path();
        let child = root.join("user");
        let leaf = child.join("build");
        fs::create_dir_all(&leaf)?;
        fs::write(leaf.join("memory.max"), "max\n")?;
        for (dir, limit, current) in [(root, 16, 15), (child.as_path(), 8, 4)] {
            fs::write(dir.join("memory.max"), (limit * MIB).to_string())?;
            fs::write(dir.join("memory.current"), (current * MIB).to_string())?;
            fs::write(dir.join("memory.stat"), format!("inactive_file {MIB}\n"))?;
        }
        for (available, expected) in [(12, 2), (1, 1)] {
            let mut memory = Memory {
                total: 32 * MIB,
                available: available * MIB,
            };
            memory.apply_limits(root, "1:cpu:/other\n0::/user/build\n")?;
            assert_eq!(memory.total, 8 * MIB);
            assert_eq!(memory.available, expected * MIB);
        }
        Ok(())
    }

    #[test]
    fn over_limit_groups_have_no_headroom_and_invalid_usage_is_an_error() -> Result<()> {
        let mount = tempfile::tempdir()?;
        let root = mount.path();
        fs::write(root.join("memory.max"), MIB.to_string())?;
        fs::write(root.join("memory.current"), (MIB + 1).to_string())?;
        fs::write(root.join("memory.stat"), "inactive_file 0\n")?;
        let mut memory = Memory::from_meminfo("MemTotal: 8192 kB\nMemAvailable: 4096 kB")?;
        memory.apply_limits(root, "0::/\n")?;
        assert_eq!(memory.available, 0);
        assert_eq!(memory.pressure(), Pressure::Critical);
        fs::write(root.join("memory.current"), "-1\n")?;
        assert!(memory.apply_limits(root, "0::/\n").is_err());
        Ok(())
    }
}
