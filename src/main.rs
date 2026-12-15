//! Buildslot command client and per-user scheduler.
mod config;
mod daemon;
mod home;
mod ipc;
mod pressure;
mod queue;
mod runner;
mod scratch;

use crate::{
    ipc::{Reply, Request},
    queue::{Budget, Claim, Owner, Poll},
    runner::Control,
};
use anyhow::{Context, Result, bail, ensure};
use lexopt::{Arg, Parser, ValueExt};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    env,
    ffi::OsString,
    fs,
    io::{self, Write},
    os::unix::ffi::OsStrExt,
    path::Path,
    process::{self, ExitCode},
    thread,
    time::{Duration, Instant},
};

const PENDING: i32 = 75;
const USAGE: &str = "Buildslot — one local build queue for coding agents and terminals

  buildslot run [--mib N] [--wait SECONDS] [--exec-timeout SECONDS] -- PROGRAM [ARGS...]
  buildslot status                 Show the queue snapshot and current resources as JSON
  buildslot cancel TICKET          Cancel a job belonging to your owner ID
  buildslot config [path | set KEY=VALUE ... | reset]
  buildslot on | off               Enable admission or admit all jobs for this user
  buildslot serve --foreground     Run without a service manager

Set BUILDSLOT_OWNER to a stable task ID in each agent. The default is your terminal session.
Budgets are estimates in MiB. Durations default to unlimited. Exit 124 indicates timeout,
130 cancellation. Other child exit codes pass through. See README.md for adapter mode.";

#[cfg(test)]
mod tests;

fn snapshot(root: &Path) -> Result<Value> {
    match fs::read(root.join("state.json")) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            Ok(queue::Queue::default().snapshot(pressure::uptime()))
        }
        Err(e) => Err(e.into()),
    }
}

fn patch(args: &[OsString]) -> Result<Value> {
    ensure!(!args.is_empty(), "expected config set KEY=VALUE ...");
    let mut update = serde_json::Map::new();
    for arg in args {
        let (key, value) = arg
            .to_str()
            .and_then(|s| s.split_once('='))
            .context("expected KEY=VALUE")?;
        let value = match value {
            "true" => json!(true),
            "false" => json!(false),
            _ => json!(
                value
                    .parse::<u64>()
                    .with_context(|| format!("invalid value for {key}"))?
            ),
        };
        ensure!(
            update.insert(key.to_owned(), value).is_none(),
            "duplicate setting {key}"
        );
    }
    Ok(Value::Object(update))
}

fn show_config(root: &Path, request: &Request) -> Result<()> {
    let Reply::Config(config) = ipc::call(root, request)? else {
        bail!("missing configuration acknowledgement");
    };
    println!("{}", serde_json::to_string_pretty(&config)?);
    Ok(())
}

fn session_id() -> Result<String> {
    if let Some(id) = env::var_os("BUILDSLOT_OWNER") {
        let id = id
            .into_string()
            .map_err(|_| anyhow::anyhow!("invalid BUILDSLOT_OWNER"))?;
        ensure!(
            !id.trim().is_empty() && id.len() <= 200 && !id.chars().any(char::is_control),
            "expected a non-empty BUILDSLOT_OWNER of at most 200 bytes"
        );
        return Ok(id);
    }
    Ok(format!(
        "terminal:{}",
        rustix::process::getsid(None)?.as_raw_nonzero()
    ))
}

fn identity(command: &[OsString], budget: Option<u64>) -> Result<String> {
    let mut digest = Sha256::new();
    digest.update(budget.unwrap_or_default().to_le_bytes());
    let cwd = env::current_dir()?;
    // Unix arguments cannot contain a NUL. Keep arbitrary non-Unicode paths intact.
    for arg in std::iter::once(cwd.as_os_str()).chain(command.iter().map(OsString::as_os_str)) {
        digest.update(arg.as_bytes());
        digest.update([0]);
    }
    Ok(format!("{:x}", digest.finalize()))
}

struct Options {
    director: Option<u32>,
    actor: String,
    call_id: Option<String>,
    mib: Option<u64>,
    wait: Option<Duration>,
    timeout: Option<Duration>,
    command: Vec<OsString>,
}

impl Options {
    fn parse(mut args: Vec<OsString>) -> Result<Self> {
        let split = args.iter().position(|v| v == "--").context(USAGE)?;
        let command = args.split_off(split + 1);
        ensure!(!command.is_empty(), "missing command after --");
        let mut flags = Parser::from_args(args);
        let mut opts = Self {
            director: None,
            actor: "terminal".to_owned(),
            call_id: None,
            mib: None,
            wait: None,
            timeout: None,
            command,
        };
        while let Some(arg) = flags.next()? {
            match arg {
                Arg::Long("client-pid") => opts.director = Some(flags.value()?.parse()?),
                Arg::Long("call-id") => opts.call_id = Some(flags.value()?.string()?),
                Arg::Long("agent") => opts.actor = flags.value()?.string()?,
                Arg::Long("mib") => opts.mib = Some(flags.value()?.parse()?),
                Arg::Long("wait") => {
                    opts.wait =
                        Some(Duration::from_secs(flags.value()?.parse()?)).filter(|t| !t.is_zero());
                }
                Arg::Long("exec-timeout") => {
                    opts.timeout =
                        Some(Duration::from_secs(flags.value()?.parse()?)).filter(|t| !t.is_zero());
                }
                _ => return Err(arg.unexpected().into()),
            }
        }
        ensure!(
            opts.mib != Some(0) && opts.director != Some(0),
            "--mib and --client-pid must be positive"
        );
        ensure!(
            opts.director.is_some() == opts.call_id.is_some(),
            "adapters must pass --client-pid and --call-id together"
        );
        ensure!(
            opts.director.is_none() || opts.wait.is_none(),
            "--wait is for synchronous callers"
        );
        ensure!(
            !opts.actor.is_empty()
                && opts.actor.len() <= 200
                && !opts.actor.chars().any(char::is_control),
            "invalid agent name"
        );
        Ok(opts)
    }

    fn run(&self, root: &Path) -> Result<i32> {
        let adapter = self.director.is_some();
        ensure!(
            !adapter || env::var_os("BUILDSLOT_OWNER").is_some(),
            "adapter mode requires BUILDSLOT_OWNER"
        );
        ensure!(
            env::var_os("BUILDSLOT_TMP").is_none(),
            "nested Buildslot jobs would double-count the same build"
        );
        let owner = Owner {
            director: self.director.unwrap_or_else(process::id),
            actor: self.actor.clone(),
            session: session_id()?,
        };
        let claim = Claim {
            owner: owner.clone(),
            digest: identity(&self.command, self.mib)?,
            mib: self.mib.unwrap_or_else(|| runner::estimate(&self.command)),
            budget: if self.mib.is_some() {
                Budget::Explicit
            } else {
                Budget::Auto
            },
            pid: process::id(),
            call: self.call_id.clone().unwrap_or_else(|| "run".into()),
        };
        let request = Request::Poll { claim };
        let start = Instant::now();
        let (key, threads) = loop {
            let Reply::Ticket(poll) = ipc::call(root, &request)? else {
                bail!("missing admission response");
            };
            match poll {
                Poll::Start { key, threads } => break (key, threads),
                Poll::Pending {
                    key,
                    position,
                    waiting_for,
                    waited_seconds,
                } => {
                    eprintln!(
                        "Pending {key} | position {position} | {} ahead | {waiting_for} | {waited_seconds}s",
                        position.saturating_sub(1)
                    );
                    if adapter {
                        return Ok(PENDING);
                    }
                    match wait_terminal(root, &key, &owner, start, self.wait)? {
                        Wait::Granted => (),
                        Wait::Cancelled => return Ok(130),
                        Wait::TimedOut => return Ok(124),
                    }
                }
            }
        };
        let result = self.execute(root, &key, threads);
        let peak = if matches!(result, Ok(0)) {
            runner::peak_mib()
        } else {
            None
        };
        if let Err(error) = ipc::call(
            root,
            &Request::Finish {
                key: key.clone(),
                peak,
            },
        ) {
            eprintln!(
                "{key}: completion unconfirmed, scheduler will reconcile the process group: {error:#}"
            );
        }
        let code = result?;
        eprintln!("Ready {key} | exit={code}");
        Ok(code)
    }

    fn execute(&self, root: &Path, key: &str, threads: Option<u32>) -> Result<i32> {
        let dir = scratch::create(root, key)?;
        let mut group = None;
        let result = runner::execute(
            &self.command,
            &dir,
            threads,
            self.timeout,
            |pgid| {
                group = Some(pgid);
                ipc::call(
                    root,
                    &Request::Started {
                        key: key.into(),
                        pgid,
                    },
                )?;
                eprintln!("Running {key} | {}", self.actor);
                Ok(())
            },
            || {
                let Ok(state) = snapshot(root) else {
                    return Control::Continue;
                };
                if state["jobs"][key]["cancelling"] == true {
                    Control::Cancel
                } else if state["policy"]["enabled"] == true && state["history"]["cpu_hot"] == true
                {
                    Control::Throttle
                } else {
                    Control::Continue
                }
            },
        );
        if !group.is_some_and(daemon::group_live) {
            scratch::retire(root, key);
        }
        result
    }
}

enum Wait {
    Granted,
    TimedOut,
    Cancelled,
}

fn wait_terminal(
    root: &Path,
    key: &str,
    owner: &Owner,
    start: Instant,
    timeout: Option<Duration>,
) -> Result<Wait> {
    let mut beat = Instant::now();
    let mut last = None;
    loop {
        if timeout.is_some_and(|t| start.elapsed() >= t) {
            ipc::call(
                root,
                &Request::Cancel {
                    key: key.into(),
                    owner: owner.clone(),
                },
            )?;
            eprintln!("Queue timeout for {key}, command did not start");
            return Ok(Wait::TimedOut);
        }
        if beat.elapsed() >= Duration::from_secs(10) {
            ipc::call(
                root,
                &Request::Beat {
                    owner: owner.clone(),
                },
            )?;
            beat = Instant::now();
        }
        let state = snapshot(root)?;
        let Some(job) = state["jobs"].get(key) else {
            eprintln!("Cancelled or expired: {key}");
            return Ok(Wait::Cancelled);
        };
        if job["phase"] == "granted" {
            return Ok(Wait::Granted);
        }
        let next = (
            job["position"].as_u64(),
            job["waiting_for"].as_str().unwrap_or_default().to_owned(),
            start.elapsed().as_secs() / 60,
        );
        if last.as_ref().is_some_and(|v| v != &next) {
            eprintln!(
                "Pending {key} | position {} | {} | {}s",
                job["position"],
                next.1,
                start.elapsed().as_secs()
            );
        }
        last = Some(next);
        thread::sleep(Duration::from_millis(300));
    }
}

fn main() -> Result<ExitCode> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    if args.is_empty() || args[0] == "--help" || args[0] == "-h" {
        println!("{USAGE}");
        return Ok(ExitCode::SUCCESS);
    }
    if args[0] == "--version" || args[0] == "-V" {
        println!("buildslot {}", env!("CARGO_PKG_VERSION"));
        return Ok(ExitCode::SUCCESS);
    }
    let root = home::runtime_dir()?;
    match args.as_slice() {
        [op] if op == "serve" => daemon::serve(&root, &ipc::activated(&root)?)?,
        [op, flag] if op == "serve" && flag == "--foreground" => home::foreground(&root)?,
        [op] if op == "status" => {
            let mut state = snapshot(&root)?;
            state["current"] = serde_json::to_value(pressure::sample(&root)?)?;
            writeln!(
                io::stdout().lock(),
                "{}",
                serde_json::to_string_pretty(&state)?
            )?;
        }
        [op] if op == "on" || op == "off" => show_config(
            &root,
            &Request::Configure {
                patch: json!({"enabled":op=="on"}),
            },
        )?,
        [op] if op == "config" => show_config(&root, &Request::ReadConfig)?,
        [op, cmd] if op == "config" && cmd == "path" => {
            println!("{}", config::path(&root)?.display());
        }
        [op, cmd] if op == "config" && cmd == "reset" => {
            show_config(&root, &Request::Configure { patch: Value::Null })?;
        }
        [op, cmd, rest @ ..] if op == "config" && cmd == "set" => show_config(
            &root,
            &Request::Configure {
                patch: patch(rest)?,
            },
        )?,
        [op, key] if op == "cancel" => {
            let key = key.to_str().context("expected a ticket ID")?.to_owned();
            let Reply::Stopped(status) = ipc::call(
                &root,
                &Request::Stop {
                    key: key.clone(),
                    session: session_id()?,
                },
            )?
            else {
                bail!("missing cancellation receipt");
            };
            println!("{key} {status}");
        }
        [op, ..] if op == "run" => {
            let code = Options::parse(args.into_iter().skip(1).collect())?.run(&root)?;
            return Ok(ExitCode::from(u8::try_from(code)?));
        }
        _ => bail!("{USAGE}"),
    }
    Ok(ExitCode::SUCCESS)
}
