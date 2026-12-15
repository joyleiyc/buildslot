# Buildslot

[简体中文](README.zh-CN.md) · [Releases](https://github.com/joyleiyc/buildslot/releases) · [Agent skill](skills/buildslot/SKILL.md) · [Roadmap](TODO.md)

Buildslot gives coding agents and terminals a shared build queue on macOS and Linux. It keeps room for your editor, agent sessions and other work when multiple repositories start compiling at once.

```sh
# Agent A, in a backend checkout
BUILDSLOT_OWNER=api buildslot run -- cargo test --workspace

# Agent B, in a different checkout
BUILDSLOT_OWNER=web buildslot run --mib 4096 -- npm run build
```

Each caller runs its own command and receives the original output and exit status. The local scheduler decides when the job can start. It needs no account, model or network service. A single Rust binary includes the service, CLI and process supervisor.

## Install

Download the [latest release](https://github.com/joyleiyc/buildslot/releases/latest) archive matching `uname -sm`, plus `SHA256SUMS`. Each archive includes the binary, installer, both guides, the agent skill and an optional OMP adapter.

| Machine | Target suffix |
| --- | --- |
| macOS on Apple silicon | `aarch64-apple-darwin` |
| macOS on Intel | `x86_64-apple-darwin` |
| Linux ARM64 | `aarch64-unknown-linux-gnu` |
| Linux x86-64 | `x86_64-unknown-linux-gnu` |

Example for Apple silicon, from the directory containing the two downloaded files:

```sh
archive=buildslot-v0.1.0-aarch64-apple-darwin.tar.gz
grep -F "  $archive" SHA256SUMS | shasum -a 256 -c -
tar -xzf "$archive"
cd "${archive%.tar.gz}"
./install.sh
export PATH="$HOME/.local/bin:$PATH"
buildslot --version
buildslot run --mib 128 -- /usr/bin/true
```

Run as your login user. Add `~/.local/bin` to your shell and agent `PATH` if needed. Linux packages target Debian 12 or compatible glibc systems with `libsqlite3.so.0`. Use `sha256sum -c -` on Linux. macOS packages are not notarized. If macOS blocks a download, verify the checksum and follow your organization's software policy or build from source.

The installer registers a per-user socket with `launchd` or `systemd --user`. A request wakes one scheduler. It exits after 60 seconds without active work. Every participating project under this account uses the same budget.

**No user service manager?** Run `./install.sh --cli-only` and keep `buildslot serve --foreground` running in another terminal. This also works for isolated testing with an absolute `BUILDSLOT_HOME` shared between the server and clients. Use a short path on a local volume to fit Unix socket path limits.

## Connect an agent

Any agent that can run shell commands can participate. Copy [the skill directory](skills/buildslot/) into its skill search path, for example `~/.agents/skills/buildslot/` for tools that discover that location. Otherwise add this instruction to the tool's project rules:

> Run each local build, heavy test or package install with `BUILDSLOT_OWNER=<stable-task-id> buildslot run -- <program> <args>`. Keep the same non-secret owner ID across calls. Wait for that job's result before declaring success. Leave unrelated work and shared caches intact.

Use one foreground job per ticket. A runner with a short command deadline can launch the CLI as a tracked job and wait for its result. `--wait` limits queue time. `--exec-timeout` starts when the program starts. Both take seconds and default to unlimited. The agent tool's own timeout still applies.

### Optional OMP integration

```sh
omp -e "$PWD/adapters/omp/buildslot.ts"
```

Run that example from the extracted archive, or pass the absolute adapter path from your project. The adapter also supports Vibe workers. It routes common single commands such as `go test ./...`, `cargo build` and `npm run build`. Use `buildslot run -- ./script.sh` for custom scripts. Avoid stacking two wrappers. Use `/buildslot status` or `/buildslot config` inside OMP.

In adapter mode the first call returns `Pending` with a queue position. The owner waits for a `Wake` notification and repeats the exact command from the same directory to consume the grant. The matching ticket binds the session, command digest, directory and budget. The process supervisor reports `Ready` with the actual exit code. This mode preserves finite tool deadlines. The standard CLI does this in one invocation.

## Operate the queue

| Command | Effect |
| --- | --- |
| `buildslot status` | Print the last queue snapshot and a fresh resource sample as JSON. |
| `buildslot config path` | Show the absolute path of the editable TOML file. |
| `buildslot config` | Read and validate the live policy. |
| `buildslot config set max_jobs=3 threads=2` | Validate all changes and write them together, preserving comments. |
| `buildslot off` / `buildslot on` | Bypass or restore admission checks for this account. |
| `buildslot config reset` | Restore the default policy, including enabled admission. |
| `BUILDSLOT_OWNER=api buildslot cancel "$ticket"` | Cancel an owned ticket, using its full ID. |

`off` admits all jobs even under critical pressure. Recording and cancellation remain available. Switching back on counts jobs already running. If you omit `BUILDSLOT_OWNER`, the CLI uses the terminal session as the owner. Owner IDs prevent accidental cancellation by another task. Processes running as the same OS account share a trust boundary.

Queue messages go to stderr. `Pending` means no command has run. `Running` identifies the ticket and `Ready` reports the result. `cancelled` removes a waiting ticket. `cancelling` asks its supervisor to stop the private process group. Wait for exit before reusing resources. Timeout returns 124 and cancellation normally returns 130. A child can also return these codes, so check stderr. If the scheduler is unreachable the CLI reports an error and does not bypass the queue.

## What controls admission?

Edit `~/.buildslot/config.toml` or use the CLI. The scheduler checks edits about every 1.5 seconds while running, and on the next wake. Invalid edits retain the last valid policy. Use `buildslot config` to see the error. Omitted fields use defaults.

| Setting | Default | Meaning |
| --- | --- | --- |
| `enabled` | `true` | Enforce the shared budget. |
| `max_jobs`, `warning_max_jobs` | `2`, `2` | Count grants as well as running jobs. Memory warnings can reduce concurrency. |
| `max_memory_percent` | `50` | Cap reservations as a percentage of total RAM. |
| `reserve_mib`, `warning_reserve_mib` | `2048`, `2560` | Memory headroom, with a floor of one eighth of system memory. |
| `low_memory_mib` | `6144` | Under this threshold, only light jobs may overlap. This also applies below 16 GiB total memory or under warning pressure. |
| `light_mib`, `default_mib`, `warning_max_mib` | `1024`, `3072`, `3072` | Light budget, regular estimate and largest job under warning pressure. |
| `threads`, `warning_threads` | `4`, `2` | Per-build thread ceilings, also bounded by available CPUs and slots. |
| `max_passes` | `2` | Limit how often light jobs may pass a heavy one blocked on memory or slots. |
| `cpu_percent`, `cpu_hot_seconds`, `cpu_recover_seconds` | `95`, `60`, `20` | Wait after sustained high CPU use and resume after recovery. |
| `disk_low_mib`, `disk_resume_mib` | `12288`, `16384` | Wait below the low watermark and resume at the higher watermark on the state volume. |

The scheduler estimates small explicit tests and single-file compiles separately from full builds. It can raise an automatic estimate using the most recent successful child peak RSS plus 25%, keeping up to 256 digests. Pass `--mib` when a command's parallel child processes need more memory. Check the limits first on small hosts. A request larger than the entire budget waits until policy or resources change.

macOS uses native memory pressure signals. Linux reads `/proc` and visible cgroup v2 memory limits. It treats at most 20% available memory as warning and at most 10% as critical. Critical pressure makes new jobs wait. Brief CPU spikes are allowed. Sustained load can lower the priority of running builds.

## Safety and recovery

- Participation is explicit. Builds outside the wrapper, container daemons and tools that ignore thread settings can still use resources. This is cooperative admission control, not OS-level isolation.
- The caller retains the actual command and environment. The scheduler stores ticket metadata and digests locally under `~/.buildslot/run/`. Do not use credentials in owner IDs. SQLite holds the recovery checkpoint. The JSON snapshot is for inspection.
- A private `TMPDIR`, `GOTMPDIR` and `BUILDSLOT_TMP` are disposable. Save deliverables elsewhere. Buildslot removes completed scratch and can reclaim registered, inactive scratch older than one hour during disk pressure. It does not prune worktrees, Docker data or shared caches.
- Tools receive thread hints such as `CARGO_BUILD_JOBS`, `GOMAXPROCS` and `BUILDSLOT_THREADS`. Avoid detached subprocesses, nested wrappers and long-lived servers. The supervisor targets its own process group on cancellation.
- After 60 seconds without a heartbeat, waiting owners yield their place until they return. Unused grants expire after 90 seconds. On restart the scheduler reconciles live process groups before reusing capacity.

## Build and verify

Use stable Rust 1.89+ with a C linker and SQLite development headers. On Debian or Ubuntu install `build-essential pkg-config libsqlite3-dev`. On macOS install Xcode Command Line Tools.

```sh
cargo fmt --all --check
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo test --locked
cargo build --locked --release
sh scripts/smoke.sh target/release/buildslot
./install.sh
```

The smoke test uses a temporary home to exercise queueing in separate projects, owner cancellation, temporary cleanup and child exit codes. The release profile optimizes for size with fat LTO, one codegen unit, symbol stripping and abort-on-panic. Buildslot links against system SQLite.

To upgrade, finish active jobs and run the new `./install.sh`. To remove the managed service and CLI, run `./install.sh --uninstall`. It leaves `~/.buildslot/` and any skill or adapter you copied in place. Stop a foreground service yourself before switching installation modes.

[Planned work](TODO.md) includes optional scheduling advice from an explicitly selected agent session over ACP or another local transport.
