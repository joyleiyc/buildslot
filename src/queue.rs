use crate::pressure::{self, History, Policy, Pressure, Reason, Sample};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

#[cfg(test)]
mod tests;

const GRANT_SECONDS: f64 = 90.;
const SKIP_AFTER: f64 = 60.;
const PROFILE_LIMIT: usize = 256;
const MAX_SAMPLE_AGE: f64 = 10.;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Owner {
    pub director: u32,
    pub session: String,
    pub actor: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub(crate) enum Budget {
    Auto,
    Explicit,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Claim {
    pub owner: Owner,
    pub digest: String,
    pub budget: Budget,
    pub call: String,
    pub mib: u64,
    pub pid: u32,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) enum Poll {
    Pending {
        key: String,
        position: usize,
        waiting_for: String,
        waited_seconds: u64,
    },
    Start {
        key: String,
        threads: Option<u32>,
    },
}

#[derive(Debug, Serialize, Deserialize, Clone, Copy)]
enum Phase {
    Queued,
    Granted {
        since: f64,
        threads: u32,
    },
    Running {
        pid: u32,
        pgid: Option<u32>,
        threads: Option<u32>,
    },
}

impl Phase {
    #[cfg(test)]
    fn threads(self) -> Option<u32> {
        match self {
            Self::Queued => None,
            Self::Granted { threads, .. } => Some(threads),
            Self::Running { threads, .. } => threads,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Job {
    pub key: String,
    owner: Owner,
    digest: String,
    call: String,
    mib: u64,
    phase: Phase,
    reason: Option<Reason>,
    queued: f64,
    heartbeat: f64,
    passes: u8,
    cancelling: bool,
}

impl Job {
    fn paused(&self, now: f64) -> bool {
        matches!(self.phase, Phase::Queued) && now - self.heartbeat >= SKIP_AFTER
    }

    fn waiting_for(&self, now: f64, sample: Option<&Sample>) -> &'static str {
        if self.paused(now) {
            return "owner inactive, allowing other jobs to pass";
        }
        if now - self.heartbeat >= 30. {
            return "waiting for owner heartbeat";
        }
        if sample.is_none() {
            return "waiting for host telemetry";
        }
        match self.reason {
            Some(Reason::Disk) => "low disk space",
            Some(Reason::Cpu) => "sustained CPU pressure",
            Some(Reason::Slots) => "waiting for a slot",
            Some(Reason::Memory) => "waiting for memory",
            None => "waiting for admission",
        }
    }
}

#[derive(Default, Debug, Serialize, Deserialize)]
pub(crate) struct Queue {
    pub jobs: Vec<Job>,
    pub policy: Policy,
    // Bounded by most recent completions. Keep only a digest and peak, never command text.
    profiles: Vec<(String, u64)>,
    pub history: History,
    pub sample: Option<Sample>,
    pub alert: Option<String>,
    pub reclaimed: usize,
}

impl Queue {
    pub fn beat(&mut self, owner: &Owner, now: f64) {
        for j in &mut self.jobs {
            if j.owner == *owner {
                j.heartbeat = now;
            }
        }
    }

    pub fn expire(&mut self, now: f64, live: impl Fn(u32) -> bool, group: impl Fn(u32) -> bool) {
        self.jobs.retain(|job| match job.phase {
            // A build can outlive its original agent session.
            Phase::Running { pid, pgid, .. } => live(pid) || pgid.is_some_and(&group),
            Phase::Granted { since, .. } => {
                live(job.owner.director) && (0.0..=GRANT_SECONDS).contains(&(now - since))
            }
            Phase::Queued => live(job.owner.director) && now >= job.queued,
        });
    }

    pub fn cancel_pending(&mut self, key: &str, owner: &Owner) {
        self.jobs.retain(|j| {
            j.key != key || j.owner != *owner || matches!(j.phase, Phase::Running { .. })
        });
    }

    pub fn request_cancel(&mut self, key: &str, session: &str) -> Result<&'static str> {
        let Some(idx) = self
            .jobs
            .iter()
            .position(|j| j.key == key && j.owner.session == session)
        else {
            anyhow::bail!("no active ticket with that ID belongs to this owner");
        };
        if matches!(self.jobs[idx].phase, Phase::Running { .. }) {
            self.jobs[idx].cancelling = true;
            Ok("cancelling")
        } else {
            self.jobs.remove(idx);
            Ok("cancelled")
        }
    }

    pub fn apply_policy(&mut self, policy: Policy, now: f64) -> bool {
        if self.policy == policy {
            return false;
        }
        self.policy = policy;
        for job in &mut self.jobs {
            if !matches!(job.phase, Phase::Running { .. }) {
                job.phase = if self.policy.enabled {
                    Phase::Queued
                } else {
                    Phase::Granted {
                        since: now,
                        threads: 1,
                    }
                };
                job.reason = None;
            }
        }
        true
    }

    pub fn started(&mut self, key: &str, supervisor: u32, group: u32) -> Result<()> {
        let job = self.jobs.iter_mut().find(|j| j.key == key);
        if let Some(Job {
            phase: Phase::Running { pid, pgid, .. },
            ..
        }) = job
            && *pid == supervisor
            && pgid.is_none()
        {
            *pgid = Some(group);
            return Ok(());
        }
        anyhow::bail!(
            "ticket {key} belongs to a different supervisor or already has a process group"
        )
    }

    pub fn finish(
        &mut self,
        key: &str,
        supervisor: u32,
        group_live: impl Fn(u32) -> bool,
        peak: Option<u64>,
    ) {
        if let Some(idx) = self.jobs.iter().position(|j| {
            j.key == key
                && matches!(j.phase,
            Phase::Running{pid,pgid,..} if pid==supervisor && !pgid.is_some_and(&group_live))
        }) {
            let job = self.jobs.remove(idx);
            if let Some(peak) = peak.filter(|n| *n > 0 && !job.cancelling) {
                self.profiles.retain(|(digest, _)| digest != &job.digest);
                if self.profiles.len() >= PROFILE_LIMIT {
                    self.profiles.remove(0);
                }
                self.profiles.push((job.digest, peak));
            }
        }
    }

    fn estimate(&self, claim: &Claim) -> u64 {
        if matches!(claim.budget, Budget::Explicit) {
            return claim.mib;
        }
        let base = if claim.mib == pressure::LIGHT_MIB {
            self.policy.light_mib
        } else {
            self.policy.default_mib
        };
        let previous = self
            .profiles
            .iter()
            .rev()
            .find(|(digest, _)| digest == &claim.digest);
        let Some((_, peak)) = previous else {
            return base;
        };
        // Measured child RSS is a lower bound for the whole process tree. Add 25%
        // margin and never reduce the declared class or exceed the feasible budget.
        let ceiling = self.sample.as_ref().map_or(u64::MAX, |s| {
            s.total_mib * self.policy.max_memory_percent / 100
        });
        base.max(peak.saturating_add(peak / 4).min(ceiling))
    }

    fn can_consume(&self, index: usize, now: f64, since: f64) -> bool {
        let Some(sample) = &self.sample else {
            return false;
        };
        if !(0.0..=GRANT_SECONDS).contains(&(now - since))
            || !(0.0..=MAX_SAMPLE_AGE).contains(&(now - sample.mono))
        {
            return false;
        }
        let mut active = 0;
        let mut reserved = 0;
        for (other, j) in self.jobs.iter().enumerate() {
            if other != index && !matches!(j.phase, Phase::Queued) {
                reserved += j.mib;
                active += 1;
                if self.policy.light_only(sample) && j.mib > self.policy.light_mib {
                    return false;
                }
            }
        }
        self.policy.permits_now(
            sample,
            &self.history,
            reserved,
            active,
            self.jobs[index].mib,
        )
    }

    pub fn poll(&mut self, claim: Claim, now: f64) -> Result<Poll> {
        ensure!(
            claim.mib > 0 && u32::try_from(claim.mib).is_ok(),
            "memory budget must fit a positive 32-bit MiB count"
        );
        let index = if let Some(index) = self
            .jobs
            .iter()
            .position(|job| job.owner == claim.owner && job.digest == claim.digest)
        {
            let job = &mut self.jobs[index];
            ensure!(
                !matches!(job.phase, Phase::Running { .. }),
                "ticket {} is already running, wait for its result",
                job.key
            );
            job.heartbeat = now;
            job.call = claim.call;
            index
        } else {
            let index = self.jobs.len();
            let mib = self.estimate(&claim);
            self.jobs.push(Job {
                key: Uuid::new_v4().simple().to_string(),
                owner: claim.owner,
                digest: claim.digest,
                call: claim.call,
                mib,
                phase: Phase::Queued,
                reason: None,
                queued: now,
                heartbeat: now,
                passes: 0,
                cancelling: false,
            });
            index
        };
        let permit = match self.jobs[index].phase {
            _ if !self.policy.enabled => Some(None),
            Phase::Granted { since, threads } if self.can_consume(index, now, since) => {
                Some(Some(threads))
            }
            _ => None,
        };
        let job = &mut self.jobs[index];
        if let Some(threads) = permit {
            job.phase = Phase::Running {
                pid: claim.pid,
                pgid: None,
                threads,
            };
            return Ok(Poll::Start {
                key: job.key.clone(),
                threads,
            });
        }
        job.phase = Phase::Queued;
        let job = &self.jobs[index];
        let position = self.jobs[..index]
            .iter()
            .filter(|j| matches!(j.phase, Phase::Queued) && !j.paused(now))
            .count()
            + 1;
        Ok(Poll::Pending {
            key: job.key.clone(),
            position,
            waiting_for: job.waiting_for(now, self.sample.as_ref()).into(),
            waited_seconds: std::time::Duration::try_from_secs_f64(now - job.queued)
                .unwrap_or_default()
                .as_secs(),
        })
    }

    pub fn step(&mut self, sample: Sample) {
        let mut count = 0;
        let mut reserved = 0;
        let mut head = None;
        let mut heavy = false;
        for (i, job) in self.jobs.iter_mut().enumerate() {
            if !matches!(job.phase, Phase::Queued) {
                count += 1;
                reserved += job.mib;
                heavy |= job.mib > self.policy.light_mib;
            } else if !job.paused(sample.mono) && head.is_none() {
                head = Some(i);
            }
            job.reason = None;
        }
        let assess = |mib| {
            let (history, mut reason) =
                self.policy
                    .assess(&sample, &self.history, reserved, count, mib);
            if reason.is_none() && heavy && self.policy.light_only(&sample) {
                reason = Some(Reason::Slots);
            }
            (history, reason)
        };
        let (mut history, reason) = assess(head.map_or(3072, |i| self.jobs[i].mib));
        if history.disk_low && !self.history.disk_low {
            self.alert = Some(Uuid::new_v4().simple().to_string());
            self.reclaimed = 0;
        }
        if matches!(reason, Some(Reason::Disk | Reason::Cpu))
            || sample.pressure == Pressure::Critical
        {
            for job in &mut self.jobs {
                job.reason = reason;
            }
        }
        if let Some(first) = head {
            self.jobs[first].reason = reason;
            let mut ready = reason.is_none().then_some(first);
            if matches!(reason, Some(Reason::Memory | Reason::Slots))
                && self.jobs[first].mib > self.policy.light_mib
                && self.jobs[first].passes < self.policy.max_passes
                && let Some((index, job)) =
                    self.jobs
                        .iter_mut()
                        .enumerate()
                        .skip(first + 1)
                        .find(|(_, job)| {
                            matches!(job.phase, Phase::Queued)
                                && !job.paused(sample.mono)
                                && job.mib <= self.policy.light_mib
                        })
            {
                let (alternate, blocked) = assess(job.mib);
                job.reason = blocked;
                if blocked.is_none() {
                    self.jobs[first].passes += 1;
                    ready = Some(index);
                    history = alternate;
                }
            }
            if let Some(index) = ready {
                self.jobs[index].phase = Phase::Granted {
                    since: sample.mono,
                    threads: self.policy.threads(&sample),
                };
            }
        }
        self.history = history;
        self.sample = Some(sample);
    }

    pub fn active(&self, now: f64) -> bool {
        self.jobs.iter().any(|j| !j.paused(now))
    }

    pub fn snapshot(&self, now: f64) -> Value {
        let mut position = 0;
        let mut jobs = serde_json::Map::new();
        for job in &self.jobs {
            let mut item = json!({"session":job.owner.session,"director":job.owner.director,"actor":job.owner.actor,
                "mib":job.mib,"queued":job.queued,"call":job.call,"cancelling":job.cancelling});
            match job.phase {
                Phase::Queued => {
                    if !job.paused(now) {
                        position += 1;
                    }
                    item["position"] = json!(position.max(1));
                    item["phase"] = json!("queued");
                    item["waiting_for"] = json!(job.waiting_for(now, self.sample.as_ref()));
                    item["waited_seconds"] = json!(
                        std::time::Duration::try_from_secs_f64(now - job.queued)
                            .unwrap_or_default()
                            .as_secs()
                    );
                }
                Phase::Granted { since, threads } => {
                    item["phase"] = json!("granted");
                    item["granted"] = json!(since);
                    item["threads"] = json!(threads);
                }
                Phase::Running { pid, pgid, threads } => {
                    item["phase"] = json!("running");
                    item["pid"] = json!(pid);
                    item["pgid"] = json!(pgid);
                    item["threads"] = json!(threads);
                }
            }
            jobs.insert(job.key.clone(), item);
        }
        json!({"jobs":jobs,"history":self.history,"sample":self.sample,"alert":self.alert,"reclaimed":self.reclaimed,"policy":self.policy})
    }
}
