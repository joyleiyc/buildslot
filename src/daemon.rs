use crate::{
    config::Config,
    ipc::{self, Reply, Request},
    pressure,
    queue::{Owner, Queue},
    scratch,
};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension};
use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    process::{Pid, test_kill_process, test_kill_process_group},
};
use std::{
    fs::{self, File},
    io,
    os::unix::{fs::OpenOptionsExt, net::UnixListener},
    path::Path,
    thread,
    time::{Duration, Instant, SystemTime},
};

#[cfg(test)]
mod tests;

const IDLE: Duration = Duration::from_secs(60);
const PERIOD: Duration = Duration::from_millis(1500);
const CHECKPOINT: f64 = 10.;
const SWEEP_PERIOD: Duration = Duration::from_secs(60);

#[cfg(target_os = "linux")]
fn boot_id() -> Result<String> {
    let mut boot =
        fs::read_to_string("/proc/sys/kernel/random/boot_id").context("read boot identity")?;
    boot.truncate(boot.trim_end().len());
    checked_boot_id(boot)
}

#[cfg(target_os = "macos")]
fn boot_id() -> Result<String> {
    let mut bytes = [0u8; 64];
    let mut len = bytes.len();
    // SAFETY: the kernel receives the exact length of the writable byte array and no input value.
    if unsafe {
        libc::sysctlbyname(
            c"kern.bootsessionuuid".as_ptr(),
            bytes.as_mut_ptr().cast(),
            &raw mut len,
            std::ptr::null_mut(),
            0,
        )
    } != 0
    {
        return Err(io::Error::last_os_error()).context("read boot identity");
    }
    let boot = std::ffi::CStr::from_bytes_until_nul(&bytes)?.to_str()?;
    checked_boot_id(boot.into())
}

fn checked_boot_id(boot: String) -> Result<String> {
    ensure!(
        uuid::Uuid::try_parse(&boot).is_ok_and(|id| !id.is_nil()),
        "invalid boot identity"
    );
    Ok(boot)
}

struct Store<'a> {
    root: &'a Path,
    _exclusive: File,
    db: Connection,
    boot: String,
    last: f64,
}

impl<'a> Store<'a> {
    fn open(root: &'a Path) -> Result<Self> {
        let lock = File::options()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(root.join("service.lock"))?;
        lock.try_lock()
            .context("another scheduler owns this runtime directory")?;
        let db = Connection::open(root.join("queue.sqlite3"))?;
        db.execute_batch("PRAGMA synchronous=FULL;
            CREATE TABLE IF NOT EXISTS checkpoint(id INTEGER PRIMARY KEY CHECK(id=1),boot TEXT NOT NULL,body BLOB NOT NULL);")?;
        Ok(Self {
            root,
            _exclusive: lock,
            db,
            boot: boot_id()?,
            last: 0.,
        })
    }

    fn load(&self) -> Result<Queue> {
        let saved: Option<(String, Vec<u8>)> = self
            .db
            .query_row("SELECT boot,body FROM checkpoint WHERE id=1", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .optional()?;
        let Some((boot, bytes)) = saved else {
            return Ok(Queue::default());
        };
        let mut queue: Queue = serde_json::from_slice(&bytes)?;
        queue.policy.validate()?;
        if boot != self.boot {
            let policy = queue.policy;
            queue = Queue::default();
            queue.policy = policy;
        }
        Ok(queue)
    }

    fn save(&mut self, q: &Queue, now: f64) -> Result<()> {
        // Keep launchd recovery armed across a crash between commit and publication.
        let marker = self.root.join("active/work");
        if q.active(now) && !marker.try_exists()? {
            File::create_new(&marker)?;
        }
        let bytes = serde_json::to_vec(q)?;
        self.db.execute(
            "INSERT OR REPLACE INTO checkpoint VALUES(1,?1,?2)",
            rusqlite::params![self.boot, bytes],
        )?;
        let mut view = tempfile::NamedTempFile::new_in(self.root)?;
        serde_json::to_writer(&mut view, &q.snapshot(now))?;
        view.persist(self.root.join("state.json"))?;
        if !q.active(now) && marker.try_exists()? {
            fs::remove_file(marker)?;
        }
        self.last = now;
        Ok(())
    }
}

pub(crate) fn live(id: u32) -> bool {
    i32::try_from(id)
        .ok()
        .and_then(Pid::from_raw)
        .is_some_and(|pid| test_kill_process(pid) != Err(rustix::io::Errno::SRCH))
}

pub(crate) fn group_live(id: u32) -> bool {
    i32::try_from(id)
        .ok()
        .and_then(Pid::from_raw)
        .is_some_and(|pid| test_kill_process_group(pid) != Err(rustix::io::Errno::SRCH))
}

fn validate(owner: &Owner) -> Result<()> {
    ensure!(live(owner.director), "session owner has exited");
    ensure!(
        !owner.session.is_empty() && !owner.actor.is_empty(),
        "missing session or actor identity"
    );
    Ok(())
}

fn process_request(
    q: &mut Queue,
    config: &mut Config,
    request: Request,
    peer: u32,
    now: f64,
) -> Result<Reply> {
    match request {
        Request::Poll { claim } => {
            validate(&claim.owner)?;
            ensure!(
                claim.pid == peer
                    && !claim.call.is_empty()
                    && claim.digest.len() == 64
                    && claim.digest.bytes().all(|b| b.is_ascii_hexdigit()),
                "invalid build request"
            );
            return Ok(Reply::Ticket(q.poll(claim, now)?));
        }
        Request::Beat { owner } => {
            ensure!(
                owner.director == peer,
                "heartbeat sender does not own the session"
            );
            q.beat(&owner, now);
        }
        Request::Cancel { key, owner } => {
            ensure!(
                owner.director == peer,
                "cancellation sender does not own the session"
            );
            q.cancel_pending(&key, &owner);
        }
        Request::Stop { key, session } => {
            return Ok(Reply::Stopped(q.request_cancel(&key, &session)?.into()));
        }
        Request::ReadConfig => return Ok(Reply::Config(q.policy.clone())),
        Request::Configure { patch } => {
            let policy = config.update(&patch)?;
            q.apply_policy(policy, now);
            return Ok(Reply::Config(q.policy.clone()));
        }
        Request::Started { key, pgid } => {
            ensure!(
                pgid > 1 && i32::try_from(pgid).is_ok(),
                "invalid process group"
            );
            q.started(&key, peer, pgid)?;
        }
        Request::Finish { key, peak } => q.finish(&key, peer, group_live, peak),
        Request::Probe => (),
    }
    Ok(Reply::Ack)
}

#[derive(Clone, Copy)]
enum Mode {
    OnDemand,
    Foreground,
}

impl Mode {
    fn should_exit(self, queue: &Queue, now: f64, elapsed: Duration) -> bool {
        matches!(self, Self::OnDemand) && elapsed >= IDLE && !queue.active(now)
    }
}

#[derive(Default)]
struct Sweep {
    worker: Option<thread::JoinHandle<Vec<String>>>,
    last: Option<Instant>,
}

impl Sweep {
    fn advance(&mut self, root: &Path, q: &mut Queue) -> Result<()> {
        if self
            .worker
            .as_ref()
            .is_some_and(thread::JoinHandle::is_finished)
            && let Some(done) = self.worker.take()
        {
            q.reclaimed += done
                .join()
                .map_err(|_| anyhow::anyhow!("scratch sweep panicked"))?
                .len();
        }
        if !q.history.disk_low {
            self.last = None;
            return Ok(());
        }
        if self.worker.is_none() && self.last.is_none_or(|at| at.elapsed() >= SWEEP_PERIOD) {
            let active = q.jobs.iter().map(|job| job.key.clone()).collect();
            let base = root.to_owned();
            let now = SystemTime::now();
            // Never block queue replies on filesystem traversal. New directories have
            // unique identities and cannot satisfy the pre-sweep expiry threshold.
            self.worker = Some(
                thread::Builder::new()
                    .name("build-scratch".into())
                    .spawn(move || scratch::reclaim(&base, &active, now))?,
            );
            self.last = Some(Instant::now());
        }
        Ok(())
    }
}

fn reload_policy(
    q: &mut Queue,
    config: &mut Config,
    last_error: &mut Option<String>,
    now: f64,
) -> bool {
    match config.refresh() {
        Ok(update) => {
            *last_error = None;
            update.is_some_and(|policy| q.apply_policy(policy, now))
        }
        Err(error) => {
            let message = format!("{error:#}");
            if last_error.as_ref() != Some(&message) {
                eprintln!("Invalid configuration. Keeping the last valid policy. {message}");
                *last_error = Some(message);
            }
            false
        }
    }
}

pub(crate) fn serve(root: &Path, listener: &UnixListener) -> Result<()> {
    serve_inner(root, listener, Mode::OnDemand)
}

pub(crate) fn serve_foreground(root: &Path, listener: &UnixListener) -> Result<()> {
    serve_inner(root, listener, Mode::Foreground)
}

fn serve_inner(root: &Path, listener: &UnixListener, mode: Mode) -> Result<()> {
    let mut store = Store::open(root)?;
    let mut q = store.load()?;
    let mut config = Config::open(root, &q.policy)?;
    let mut last_error = None;
    let mut sweep = Sweep::default();
    let mut last_busy = Instant::now();
    let mut next = Instant::now();
    let mut first = true;
    loop {
        let now = pressure::uptime();
        if Instant::now() >= next {
            let changed = reload_policy(&mut q, &mut config, &mut last_error, now);
            let prior = serde_json::to_vec(&q.jobs)?;
            let was_low = q.history.disk_low;
            let was_active = q.active(store.last);
            let prior_count = q.reclaimed;
            q.expire(now, live, group_live);
            if first || changed || q.active(now) || was_low {
                match pressure::sample(root) {
                    Ok(sample) => q.step(sample),
                    Err(e) => {
                        q.sample = None;
                        eprintln!("Resource sampling failed. Requests remain queued. {e:#}");
                    }
                }
            }
            sweep.advance(root, &mut q)?;
            if first
                || changed
                || prior != serde_json::to_vec(&q.jobs)?
                || was_low != q.history.disk_low
                || prior_count != q.reclaimed
                || was_active != q.active(now)
                || (q.active(now) && now - store.last >= CHECKPOINT)
            {
                store.save(&q, now)?;
            }
            first = false;
            next = Instant::now() + PERIOD;
        }
        if q.active(now) {
            last_busy = Instant::now();
        }
        if mode.should_exit(&q, now, last_busy.elapsed()) && sweep.worker.is_none() {
            return Ok(());
        }
        let mut fds = [PollFd::new(listener, PollFlags::IN)];
        let timeout = Timespec::try_from(next.saturating_duration_since(Instant::now()))
            .context("invalid timer interval")?;
        match poll(&mut fds, Some(&timeout)) {
            Ok(0) | Err(rustix::io::Errno::INTR) => continue,
            Ok(_) => (),
            Err(e) => return Err(e.into()),
        }
        let (mut stream, _) = match listener.accept() {
            Ok(pair) => pair,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            Err(e) => return Err(e.into()),
        };
        let now = pressure::uptime();
        let response = ipc::request(&stream).and_then(|(req, peer)| {
            let checkpoint = match req {
                Request::ReadConfig => config
                    .refresh()?
                    .is_some_and(|policy| q.apply_policy(policy, now)),
                Request::Probe | Request::Configure { .. } => {
                    next = Instant::now();
                    first = true;
                    !matches!(req, Request::Probe)
                }
                // A poll between ticks must observe edits, especially re-enabling limits.
                Request::Poll { .. } => {
                    if reload_policy(&mut q, &mut config, &mut last_error, now) {
                        store.save(&q, now)?;
                    }
                    true
                }
                Request::Beat { .. } => false,
                _ => true,
            };
            let reply = process_request(&mut q, &mut config, req, peer, now)?;
            Ok((reply, checkpoint))
        });
        let reply = match response {
            Ok((reply, checkpoint)) => {
                if checkpoint {
                    store.save(&q, now)?;
                }
                if q.active(now) {
                    last_busy = Instant::now();
                }
                reply
            }
            Err(error) => Reply::Error(format!("{error:#}")),
        };
        if let Err(error) = ipc::respond(&mut stream, &reply) {
            eprintln!("Failed to send scheduler reply. {error:#}");
        }
    }
}
